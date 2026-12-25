mod metering;

use crate::config::{
    Config, JudgeProxy, NativeRunner, Provider, duration_fits_instant, is_valid_judge_proxy_name,
};
use crate::fs_safe::proc_fd_child_path;
use crate::spend::TokenCounts;
use agent::auth::{AuthError, classify_transport_error, resolve_token_for_proxy};
use metering::{ResponseMeter, SlotUsageLedger, normalize_agent_request_body};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{DirBuilder, File};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const PROXY_SOCKET_INSIDE: &str = "/run/smenos-proxy.sock";
pub const JUDGE_PROXY_DIR_INSIDE: &str = "/run/smenos-proxy";
const PROXY_DIR_PREFIX: &str = "smenos-proxy";
const SOCKET_DIR_MODE: u32 = 0o700;
const SOCKET_FILE_MODE: u32 = 0o600;
const UNIX_SUN_PATH_LIMIT: usize = 107;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_POLL_SLICE: Duration = Duration::from_millis(200);
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(10);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_UPSTREAM_TIMEOUT_SECONDS: u64 = 600;
const POST_DISCONNECT_DRAIN_BYTES_MAX: u64 = 32 * 1024 * 1024;
const MAX_CONNECTIONS_PER_AGENT: usize = 64;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_REQUEST_BODY_BYTES: u64 = 64 * 1024 * 1024;
const HEADER_END: &[u8] = b"\r\n\r\n";
pub use agent::auth::validate_base_url;
const MAX_CHUNK_LINE_BYTES: usize = 1024;
const PROXY_ERROR_HEADER: &str = "X-Smenos-Proxy-Error";

static PROXY_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
struct UpstreamTarget {
    provider: Provider,
    expected_path: &'static str,
    upstream_url: String,
    auth_file: PathBuf,
}

struct AgentUpstream {
    target: RwLock<UpstreamTarget>,
    timeout: Duration,
    http: ureq::Agent,
    ledger: Option<SlotUsageLedger>,
}

pub struct Proxy {
    directory: PathBuf,
    sockets: Vec<PathBuf>,
    agent_upstreams: Vec<Arc<AgentUpstream>>,
    judge_sockets: BTreeMap<String, PathBuf>,
    usage_dir: Option<PathBuf>,
    authoritative_builtin: bool,
    shutdown: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

pub fn judge_proxy_socket_inside(name: &str) -> String {
    assert!(
        is_valid_judge_proxy_name(name),
        "validated judge_proxy endpoint name: {name:?}"
    );
    format!("{JUDGE_PROXY_DIR_INSIDE}/{name}.sock")
}

fn socket_access_path(
    directory: &Path,
    socket_path: &Path,
) -> Result<(Option<File>, PathBuf), String> {
    if socket_path.as_os_str().as_encoded_bytes().len() < UNIX_SUN_PATH_LIMIT {
        return Ok((None, socket_path.to_path_buf()));
    }
    let Some(file_name) = socket_path.file_name().and_then(OsStr::to_str) else {
        unreachable!("proxy socket path has a UTF-8 file name");
    };
    let dir = File::open(directory).map_err(|error| {
        format!(
            "cannot open proxy socket directory {}: {error}",
            directory.display()
        )
    })?;
    let path = proc_fd_child_path(&dir, file_name);
    Ok((Some(dir), path))
}

struct ConnectionSlot {
    active: Arc<(Mutex<usize>, Condvar)>,
}

impl ConnectionSlot {
    fn try_acquire(active: &Arc<(Mutex<usize>, Condvar)>, limit: usize) -> Option<Self> {
        let (lock, _) = &**active;
        let mut guard = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if *guard >= limit {
            return None;
        }
        *guard += 1;
        Some(Self {
            active: Arc::clone(active),
        })
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.active;
        let mut guard = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = guard.saturating_sub(1);
        if *guard == 0 {
            cvar.notify_all();
        }
    }
}

fn is_tchar(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(is_tchar)
}

fn is_valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte == b'\t' || (byte >= 0x20 && byte != 0x7f))
}

fn build_upstream_target(
    provider: Provider,
    api_base: &str,
    auth_file: PathBuf,
) -> Result<UpstreamTarget, String> {
    validate_base_url(api_base)?;
    let expected_path = provider.endpoint_path();
    let upstream_url = format!("{}{expected_path}", api_base.trim_end_matches('/'));
    Ok(UpstreamTarget {
        provider,
        expected_path,
        upstream_url,
        auth_file,
    })
}

fn build_http_pool(timeout: Duration) -> ureq::Agent {
    let upstream_timeout = effective_upstream_timeout(timeout);
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_connect(Some(UPSTREAM_CONNECT_TIMEOUT))
            .timeout_global(upstream_timeout)
            .build(),
    )
}

fn agent_upstream(
    config: &Config,
    native: &NativeRunner<'_>,
    ledger: Option<SlotUsageLedger>,
) -> Result<AgentUpstream, String> {
    let target = build_upstream_target(
        native.provider,
        native.api_base,
        native.auth_file.to_path_buf(),
    )?;
    let timeout_seconds = config
        .agent
        .get("model_call_seconds_max")
        .and_then(Value::as_u64)
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT_UPSTREAM_TIMEOUT_SECONDS);
    let timeout = Duration::from_secs(timeout_seconds);
    Ok(AgentUpstream {
        target: RwLock::new(target),
        timeout,
        http: build_http_pool(timeout),
        ledger,
    })
}

fn judge_upstream(
    judge_proxy: &JudgeProxy,
    judge_time_limit_seconds: u64,
) -> Result<AgentUpstream, String> {
    let target = build_upstream_target(
        judge_proxy.provider,
        &judge_proxy.api_base,
        judge_proxy.auth_file.clone(),
    )?;
    let timeout_seconds = judge_proxy
        .timeout_seconds
        .unwrap_or(judge_time_limit_seconds);
    assert!(
        timeout_seconds > 0,
        "validated judge proxy timeout is above zero"
    );
    let timeout = Duration::from_secs(timeout_seconds);
    Ok(AgentUpstream {
        target: RwLock::new(target),
        timeout,
        http: build_http_pool(timeout),
        ledger: None,
    })
}

fn create_private_directory() -> Result<PathBuf, String> {
    let base = Path::new("/tmp");
    let pid = std::process::id();
    loop {
        let sequence = PROXY_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = base.join(format!("{PROXY_DIR_PREFIX}-{pid}-{sequence}"));
        match DirBuilder::new().mode(SOCKET_DIR_MODE).create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "cannot create proxy socket directory {}: {error}",
                    candidate.display()
                ));
            }
        }
    }
}

impl Proxy {
    pub fn start(
        config: &Config,
        judge_time_limit_seconds: u64,
        include_agents: bool,
        usage_dir: Option<PathBuf>,
        authoritative_builtin: bool,
        seed_tokens: &[TokenCounts],
    ) -> Result<Self, String> {
        assert!(
            include_agents || config.judge_proxy.is_some(),
            "proxy is started only for agent proxies or judge_proxy"
        );
        let directory = create_private_directory()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut proxy = Self {
            directory,
            sockets: Vec::new(),
            agent_upstreams: Vec::new(),
            judge_sockets: BTreeMap::new(),
            usage_dir,
            authoritative_builtin,
            shutdown,
            threads: Vec::new(),
        };
        if include_agents {
            proxy.grow_agents_with_seeds(config, seed_tokens)?;
        }
        if let Some(judge_proxy) = &config.judge_proxy {
            assert!(
                !judge_proxy.is_empty(),
                "validated judge_proxy has at least one endpoint"
            );
            for (name, endpoint) in judge_proxy {
                assert!(
                    is_valid_judge_proxy_name(name),
                    "validated judge_proxy endpoint name: {name:?}"
                );
                let upstream = Arc::new(judge_upstream(endpoint, judge_time_limit_seconds)?);
                let socket_path = proxy.spawn_listener(&format!("judge-{name}.sock"), upstream)?;
                let replaced = proxy.judge_sockets.insert(name.clone(), socket_path);
                assert!(
                    replaced.is_none(),
                    "judge_proxy endpoint names are distinct"
                );
            }
        }
        assert!(
            !proxy.threads.is_empty(),
            "started proxy has at least one listener"
        );
        Ok(proxy)
    }

    fn grow_agents_with_seeds(
        &mut self,
        config: &Config,
        seed_tokens: &[TokenCounts],
    ) -> Result<(), String> {
        let current = self.sockets.len() as u32;
        if config.agents <= current {
            return Ok(());
        }
        let add = (config.agents - current) as usize;
        self.sockets.reserve(add);
        self.agent_upstreams.reserve(add);
        for agent in (current + 1)..=config.agents {
            let native = config.runner_for_agent(agent);
            let seed = seed_tokens
                .get(agent as usize - 1)
                .copied()
                .unwrap_or_default();
            let ledger = SlotUsageLedger::load(
                self.usage_dir.as_deref(),
                agent,
                self.authoritative_builtin,
                seed,
            )?;
            let upstream = Arc::new(agent_upstream(config, &native, Some(ledger))?);
            let socket_path =
                self.spawn_listener(&format!("{agent}.sock"), Arc::clone(&upstream))?;
            self.sockets.push(socket_path);
            self.agent_upstreams.push(upstream);
        }
        Ok(())
    }

    pub fn start_judge_only(
        judge_proxy: &BTreeMap<String, JudgeProxy>,
        judge_time_limit_seconds: u64,
    ) -> Result<Self, String> {
        assert!(
            !judge_proxy.is_empty(),
            "validated judge_proxy has at least one endpoint"
        );
        let directory = create_private_directory()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut proxy = Self {
            directory,
            sockets: Vec::new(),
            agent_upstreams: Vec::new(),
            judge_sockets: BTreeMap::new(),
            usage_dir: None,
            authoritative_builtin: false,
            shutdown,
            threads: Vec::new(),
        };
        for (name, endpoint) in judge_proxy {
            assert!(
                is_valid_judge_proxy_name(name),
                "validated judge_proxy endpoint name: {name:?}"
            );
            let upstream = Arc::new(judge_upstream(endpoint, judge_time_limit_seconds)?);
            let socket_path = proxy.spawn_listener(&format!("judge-{name}.sock"), upstream)?;
            let replaced = proxy.judge_sockets.insert(name.clone(), socket_path);
            assert!(
                replaced.is_none(),
                "judge_proxy endpoint names are distinct"
            );
        }
        assert!(
            !proxy.threads.is_empty(),
            "started proxy has at least one listener"
        );
        Ok(proxy)
    }

    fn spawn_listener(
        &mut self,
        file_name: &str,
        upstream: Arc<AgentUpstream>,
    ) -> Result<PathBuf, String> {
        let socket_path = self.directory.join(file_name);
        let (_dir, bind_path) = socket_access_path(&self.directory, &socket_path)?;
        let listener = UnixListener::bind(&bind_path).map_err(|error| {
            format!(
                "cannot bind proxy socket {}: {error}",
                socket_path.display()
            )
        })?;
        std::fs::set_permissions(
            &socket_path,
            std::fs::Permissions::from_mode(SOCKET_FILE_MODE),
        )
        .map_err(|error| {
            format!(
                "cannot set permissions on proxy socket {}: {error}",
                socket_path.display()
            )
        })?;
        let shutdown = Arc::clone(&self.shutdown);
        let handle = std::thread::Builder::new()
            .spawn(move || {
                accept_loop(listener, upstream, shutdown);
            })
            .map_err(|error| {
                format!("cannot start proxy listener thread for {file_name}: {error}")
            })?;
        self.threads.push(handle);
        Ok(socket_path)
    }

    pub fn has_agent_sockets(&self) -> bool {
        !self.sockets.is_empty()
    }

    pub fn agent_socket(&self, agent: u32) -> Option<&Path> {
        let idx = agent.checked_sub(1)? as usize;
        self.sockets.get(idx).map(PathBuf::as_path)
    }

    pub fn socket_for_agent(&self, agent: u32) -> &Path {
        assert!(
            agent >= 1 && agent as usize <= self.sockets.len(),
            "agent {agent} is out of range 1..={}",
            self.sockets.len()
        );
        &self.sockets[agent as usize - 1]
    }

    pub fn reset_agent_usage(&self, agent: u32) -> Result<(), String> {
        if self.agent_upstreams.is_empty() {
            return Ok(());
        }
        assert!(
            agent >= 1 && agent as usize <= self.agent_upstreams.len(),
            "agent {agent} is out of range 1..={}",
            self.agent_upstreams.len()
        );
        if let Some(ledger) = &self.agent_upstreams[agent as usize - 1].ledger {
            ledger.reset()?;
        }
        Ok(())
    }

    pub fn update_agent_upstream(
        &self,
        agent: u32,
        provider: Provider,
        api_base: &str,
        auth_file: PathBuf,
    ) -> Result<(), String> {
        assert!(
            agent >= 1 && agent as usize <= self.agent_upstreams.len(),
            "agent {agent} is out of range 1..={}",
            self.agent_upstreams.len()
        );
        let next = build_upstream_target(provider, api_base, auth_file)?;
        let mut guard = match self.agent_upstreams[agent as usize - 1].target.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = next;
        Ok(())
    }

    pub fn judge_sockets(&self) -> &BTreeMap<String, PathBuf> {
        &self.judge_sockets
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = std::fs::set_permissions(
            &self.directory,
            std::fs::Permissions::from_mode(SOCKET_DIR_MODE),
        );
        for socket in self.sockets.iter().chain(self.judge_sockets.values()) {
            let _ =
                std::fs::set_permissions(socket, std::fs::Permissions::from_mode(SOCKET_FILE_MODE));
            if let Ok((_dir, access_path)) = socket_access_path(&self.directory, socket) {
                let _ = UnixStream::connect(&access_path);
            }
        }
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn accept_loop(listener: UnixListener, upstream: Arc<AgentUpstream>, shutdown: Arc<AtomicBool>) {
    let active = Arc::new((Mutex::new(0usize), Condvar::new()));
    let mut conn_handles: Vec<JoinHandle<()>> = Vec::new();
    loop {
        let mut idx = 0;
        while idx < conn_handles.len() {
            if conn_handles[idx].is_finished() {
                let _ = conn_handles.swap_remove(idx).join();
            } else {
                idx += 1;
            }
        }
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let mut stream = match listener.accept() {
            Ok((stream, _)) => {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                stream
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                if shutdown.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(ACCEPT_ERROR_BACKOFF);
                continue;
            }
        };
        let Some(slot) = ConnectionSlot::try_acquire(&active, MAX_CONNECTIONS_PER_AGENT) else {
            send_proxy_error(
                &mut stream,
                "503 Service Unavailable",
                "retry",
                "host proxy connection limit reached",
            );
            continue;
        };
        let fallback = stream.try_clone().ok();
        let upstream = Arc::clone(&upstream);
        let conn_shutdown = Arc::clone(&shutdown);
        match std::thread::Builder::new().spawn(move || {
            let _slot = slot;
            handle_client(stream, &upstream, &conn_shutdown);
        }) {
            Ok(handle) => conn_handles.push(handle),
            Err(_) => {
                if let Some(mut fallback) = fallback {
                    send_proxy_error(
                        &mut fallback,
                        "503 Service Unavailable",
                        "retry",
                        "host proxy could not start worker thread",
                    );
                }
            }
        }
    }
    let all_finished = {
        let (lock, cvar) = &*active;
        let guard = match lock.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        match cvar.wait_timeout_while(guard, SHUTDOWN_JOIN_TIMEOUT, |count| *count > 0) {
            Ok((_, timeout)) => !timeout.timed_out(),
            Err(poisoned) => !poisoned.into_inner().1.timed_out(),
        }
    };
    for handle in conn_handles {
        if all_finished || handle.is_finished() {
            let _ = handle.join();
        }
    }
}

fn close_gracefully(stream: &mut UnixStream) {
    let _ = stream.shutdown(Shutdown::Write);
    let Some(deadline) = Instant::now().checked_add(CLOSE_DRAIN_TIMEOUT) else {
        let _ = stream.shutdown(Shutdown::Read);
        return;
    };
    let mut drained = 0usize;
    let mut buffer = [0u8; 4096];
    while drained < MAX_HEADER_BYTES {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(remaining));
        let limit = buffer.len().min(MAX_HEADER_BYTES - drained);
        match stream.read(&mut buffer[..limit]) {
            Ok(0) => break,
            Ok(count) => drained += count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.shutdown(Shutdown::Read);
}

fn send_status_body(stream: &mut UnixStream, status: &str, body: &str) {
    assert!(
        !body.is_empty(),
        "proxy status error body must not be empty"
    );
    let bytes = body.as_bytes();
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    if stream.write_all(head.as_bytes()).is_ok()
        && stream.write_all(bytes).is_ok()
        && stream.flush().is_ok()
    {
        close_gracefully(stream);
    } else {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

fn send_proxy_error(stream: &mut UnixStream, status: &str, kind: &str, body: &str) {
    let effective = if body.trim().is_empty() { status } else { body };
    let bytes = effective.as_bytes();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\n{PROXY_ERROR_HEADER}: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(bytes);
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(HEADER_END.len())
        .position(|window| window == HEADER_END)
}

enum HeadRead {
    Closed,
    Head { head: Vec<u8>, leftover: Vec<u8> },
    TooLarge,
    BadRequest,
    Timeout,
}

fn read_request_head_with_timeout(
    stream: &mut UnixStream,
    timeout: Duration,
    shutdown: &AtomicBool,
) -> HeadRead {
    let deadline = Instant::now().checked_add(timeout);
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if shutdown.load(Ordering::Relaxed) {
            return HeadRead::Closed;
        }
        if let Some(deadline) = deadline {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return HeadRead::Timeout;
            };
            if remaining.is_zero() {
                return HeadRead::Timeout;
            }
            let _ = stream.set_read_timeout(Some(remaining.min(SHUTDOWN_POLL_SLICE)));
        } else {
            let _ = stream.set_read_timeout(Some(SHUTDOWN_POLL_SLICE));
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                if buffer.is_empty() {
                    return HeadRead::Closed;
                }
                return HeadRead::BadRequest;
            }
            Ok(count) => {
                buffer.extend_from_slice(&chunk[..count]);
                if let Some(end) = find_header_end(&buffer) {
                    if end > MAX_HEADER_BYTES {
                        return HeadRead::TooLarge;
                    }
                    let leftover = buffer[end + HEADER_END.len()..].to_vec();
                    buffer.truncate(end);
                    return HeadRead::Head {
                        head: buffer,
                        leftover,
                    };
                }
                if buffer.len() > MAX_HEADER_BYTES {
                    return HeadRead::TooLarge;
                }
            }
            Err(error)
                if error.kind() == ErrorKind::WouldBlock || error.kind() == ErrorKind::TimedOut =>
            {
                if shutdown.load(Ordering::Relaxed) {
                    return HeadRead::Closed;
                }
                if deadline.is_some_and(|limit| Instant::now() >= limit) {
                    return HeadRead::Timeout;
                }
                continue;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return HeadRead::Closed,
        }
    }
}

fn is_valid_method(method: &str) -> bool {
    !method.is_empty()
        && method
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte == b'-')
}

enum BodyFraming {
    None,
    ContentLength(u64),
    Chunked,
}

struct ForwardHeaders<'a> {
    headers: Vec<(&'a str, &'a str)>,
    framing: BodyFraming,
}

fn is_allowed_request_header(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "content-type" | "accept" | "session_id" | "anthropic-version" | "anthropic-beta"
    )
}

fn parse_forward_headers<'a>(headers: &[&'a str]) -> Result<ForwardHeaders<'a>, ()> {
    let mut forwarded = Vec::new();
    let mut content_length: Option<u64> = None;
    let mut chunked = false;
    for line in headers {
        let Some((name, raw_value)) = line.split_once(':') else {
            return Err(());
        };
        if !is_valid_header_name(name) || !is_valid_header_value(raw_value) {
            return Err(());
        }
        let value = raw_value.trim_matches([' ', '\t']);
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "content-length" => {
                if content_length.is_some()
                    || value.is_empty()
                    || !value.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return Err(());
                }
                let parsed: u64 = value.parse().map_err(|_| ())?;
                content_length = Some(parsed);
            }
            "transfer-encoding" => {
                if chunked || !value.eq_ignore_ascii_case("chunked") {
                    return Err(());
                }
                chunked = true;
            }
            other if is_allowed_request_header(other) => {
                forwarded.push((name, value));
            }
            _ => {}
        }
    }
    if chunked && content_length.is_some() {
        return Err(());
    }
    let framing = if chunked {
        BodyFraming::Chunked
    } else if let Some(length) = content_length {
        BodyFraming::ContentLength(length)
    } else {
        BodyFraming::None
    };
    Ok(ForwardHeaders {
        headers: forwarded,
        framing,
    })
}

struct DeadlineReader<'a> {
    stream: &'a mut UnixStream,
    deadline: Option<Instant>,
    shutdown: &'a AtomicBool,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.shutdown.load(Ordering::Relaxed) {
                return Err(std::io::Error::new(
                    ErrorKind::ConnectionAborted,
                    "proxy shutting down",
                ));
            }
            if let Some(deadline) = self.deadline {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "request body timed out",
                    ));
                };
                if remaining.is_zero() {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "request body timed out",
                    ));
                };
                let _ = self
                    .stream
                    .set_read_timeout(Some(remaining.min(SHUTDOWN_POLL_SLICE)));
            } else {
                let _ = self.stream.set_read_timeout(Some(SHUTDOWN_POLL_SLICE));
            }
            match self.stream.read(buf) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock
                        || error.kind() == ErrorKind::TimedOut =>
                {
                    if self.shutdown.load(Ordering::Relaxed) {
                        return Err(std::io::Error::new(
                            ErrorKind::ConnectionAborted,
                            "proxy shutting down",
                        ));
                    }
                    if self.deadline.is_some_and(|limit| Instant::now() >= limit) {
                        return Err(std::io::Error::new(
                            ErrorKind::TimedOut,
                            "request body timed out",
                        ));
                    }
                    continue;
                }
                other => return other,
            }
        }
    }
}

enum BodyReadError {
    BadRequest,
    TooLarge,
    Timeout,
}

fn read_crlf_line_capped<R: BufRead>(
    reader: &mut R,
    limit: usize,
) -> Result<Vec<u8>, BodyReadError> {
    let mut line = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == ErrorKind::TimedOut => {
                return Err(BodyReadError::Timeout);
            }
            Err(_) => return Err(BodyReadError::BadRequest),
        };
        if available.is_empty() {
            return Err(BodyReadError::BadRequest);
        }
        let take = match available.iter().position(|byte| *byte == b'\n') {
            Some(pos) => pos + 1,
            None => available.len(),
        };
        if line.len() + take > limit {
            return Err(BodyReadError::BadRequest);
        }
        line.extend_from_slice(&available[..take]);
        reader.consume(take);
        if line.ends_with(b"\n") {
            if !line.ends_with(b"\r\n") || line[..line.len() - 2].contains(&b'\r') {
                return Err(BodyReadError::BadRequest);
            }
            return Ok(line);
        }
    }
}

fn read_request_body(
    client: &mut UnixStream,
    leftover: &[u8],
    framing: BodyFraming,
    timeout: Duration,
    shutdown: &AtomicBool,
) -> Result<Vec<u8>, BodyReadError> {
    let deadline = Instant::now().checked_add(timeout);
    let reader = DeadlineReader {
        stream: client,
        deadline,
        shutdown,
    };
    let mut chained = leftover.chain(reader);
    match framing {
        BodyFraming::None => Ok(Vec::new()),
        BodyFraming::ContentLength(expected) => {
            if expected > MAX_REQUEST_BODY_BYTES {
                return Err(BodyReadError::TooLarge);
            }
            let mut body = Vec::new();
            let mut remaining = expected;
            let mut buf = [0u8; 8192];
            while remaining > 0 {
                let to_read = usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
                match chained.read(&mut buf[..to_read]) {
                    Ok(0) => return Err(BodyReadError::BadRequest),
                    Ok(count) => {
                        body.extend_from_slice(&buf[..count]);
                        remaining -= count as u64;
                    }
                    Err(error) if error.kind() == ErrorKind::TimedOut => {
                        return Err(BodyReadError::Timeout);
                    }
                    Err(_) => return Err(BodyReadError::BadRequest),
                }
            }
            Ok(body)
        }
        BodyFraming::Chunked => {
            let mut buffered = BufReader::new(chained);
            let mut body = Vec::new();
            let mut total: u64 = 0;
            loop {
                let line = read_crlf_line_capped(&mut buffered, MAX_CHUNK_LINE_BYTES)?;
                let text = std::str::from_utf8(&line).map_err(|_| BodyReadError::BadRequest)?;
                let without_crlf = &text[..text.len() - 2];
                let hex = without_crlf.split(';').next().unwrap_or("");
                if hex.is_empty() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err(BodyReadError::BadRequest);
                }
                let size = u64::from_str_radix(hex, 16).map_err(|_| BodyReadError::BadRequest)?;
                if size == 0 {
                    loop {
                        let trailer = read_crlf_line_capped(&mut buffered, MAX_CHUNK_LINE_BYTES)?;
                        if trailer == b"\r\n" {
                            return Ok(body);
                        }
                    }
                }
                total = total.checked_add(size).ok_or(BodyReadError::TooLarge)?;
                if total > MAX_REQUEST_BODY_BYTES {
                    return Err(BodyReadError::TooLarge);
                }
                let mut remaining = size;
                let mut buf = [0u8; 8192];
                while remaining > 0 {
                    let to_read =
                        usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
                    match buffered.read(&mut buf[..to_read]) {
                        Ok(0) => return Err(BodyReadError::BadRequest),
                        Ok(count) => {
                            body.extend_from_slice(&buf[..count]);
                            remaining -= count as u64;
                        }
                        Err(error) if error.kind() == ErrorKind::TimedOut => {
                            return Err(BodyReadError::Timeout);
                        }
                        Err(_) => return Err(BodyReadError::BadRequest),
                    }
                }
                let mut crlf = [0u8; 2];
                match buffered.read_exact(&mut crlf) {
                    Ok(()) if crlf == *b"\r\n" => {}
                    Ok(()) => return Err(BodyReadError::BadRequest),
                    Err(error) if error.kind() == ErrorKind::TimedOut => {
                        return Err(BodyReadError::Timeout);
                    }
                    Err(_) => return Err(BodyReadError::BadRequest),
                }
            }
        }
    }
}

fn host_auth_token(http: &ureq::Agent, target: &UpstreamTarget) -> Result<String, AuthError> {
    resolve_token_for_proxy(http, target.provider, None, &target.auth_file, None)
}

fn should_forward_response_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !matches!(
        lower.as_str(),
        "transfer-encoding"
            | "content-length"
            | "content-encoding"
            | "connection"
            | "keep-alive"
            | "upgrade"
            | "te"
            | "proxy-authenticate"
            | "proxy-connection"
            | "x-smenos-proxy-error"
    )
}

fn stream_upstream_response(
    client: &mut UnixStream,
    response: ureq::http::Response<ureq::Body>,
    provider: Provider,
    ledger: Option<&SlotUsageLedger>,
    generation: u64,
    shutdown: &AtomicBool,
) {
    let _ = client.set_write_timeout(Some(HEADER_READ_TIMEOUT));
    let status = response.status();
    let status_code = status.as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut meter = if (200..300).contains(&status_code) {
        ledger.map(|_| ResponseMeter::new(provider, content_type.as_deref()))
    } else {
        None
    };
    let commit_meter = |meter: Option<ResponseMeter>| {
        if let Some(active_meter) = meter {
            let _ = active_meter.finish_and_commit(ledger, generation);
        }
    };
    let reason = status.canonical_reason().unwrap_or("");
    let mut head = format!("HTTP/1.1 {status_code} {reason}\r\n");
    for (name, value) in response.headers() {
        let name_str = name.as_str();
        if !should_forward_response_header(name_str) || !is_valid_header_name(name_str) {
            continue;
        }
        let Ok(value_str) = value.to_str() else {
            continue;
        };
        if !is_valid_header_value(value_str) {
            continue;
        }
        head.push_str(name_str);
        head.push_str(": ");
        head.push_str(value_str);
        head.push_str("\r\n");
    }
    head.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    let mut client_alive = true;
    let mut post_disconnect_drained: u64 = 0;
    if client.write_all(head.as_bytes()).is_err() || client.flush().is_err() {
        let _ = client.shutdown(Shutdown::Both);
        if meter.is_none() {
            return;
        }
        client_alive = false;
    }
    let mut reader = response.into_body().into_reader();
    let mut buf = [0u8; 4096];
    loop {
        if shutdown.load(Ordering::Relaxed) {
            commit_meter(meter);
            if client_alive {
                let _ = client.shutdown(Shutdown::Both);
            }
            return;
        }
        match reader.read(&mut buf) {
            Ok(0) => {
                commit_meter(meter);
                if client_alive {
                    let _ = client.write_all(b"0\r\n\r\n");
                    let _ = client.flush();
                    let _ = client.shutdown(Shutdown::Both);
                }
                return;
            }
            Ok(count) => {
                if let Some(active_meter) = meter.as_mut() {
                    active_meter.feed_and_commit(&buf[..count], ledger, generation);
                }
                if client_alive {
                    let prefix = format!("{count:x}\r\n");
                    if client.write_all(prefix.as_bytes()).is_err()
                        || client.write_all(&buf[..count]).is_err()
                        || client.write_all(b"\r\n").is_err()
                        || client.flush().is_err()
                    {
                        let _ = client.shutdown(Shutdown::Both);
                        if meter.is_none() {
                            return;
                        }
                        client_alive = false;
                    }
                } else {
                    post_disconnect_drained = post_disconnect_drained.saturating_add(count as u64);
                    if post_disconnect_drained >= POST_DISCONNECT_DRAIN_BYTES_MAX {
                        commit_meter(meter);
                        return;
                    }
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                commit_meter(meter);
                if client_alive {
                    let _ = client.shutdown(Shutdown::Both);
                }
                return;
            }
        }
    }
}

fn effective_upstream_timeout(timeout: Duration) -> Option<Duration> {
    duration_fits_instant(timeout).then_some(timeout)
}

fn handle_client(mut client: UnixStream, upstream: &AgentUpstream, shutdown: &AtomicBool) {
    let target = match upstream.target.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    let generation = upstream
        .ledger
        .as_ref()
        .map_or(0, SlotUsageLedger::current_generation);
    let (head, leftover) =
        match read_request_head_with_timeout(&mut client, HEADER_READ_TIMEOUT, shutdown) {
            HeadRead::Closed => return,
            HeadRead::TooLarge => {
                send_status_body(
                    &mut client,
                    "431 Request Header Fields Too Large",
                    "request headers exceed 16 KiB limit",
                );
                return;
            }
            HeadRead::BadRequest => {
                send_status_body(
                    &mut client,
                    "400 Bad Request",
                    "malformed HTTP request head",
                );
                return;
            }
            HeadRead::Timeout => {
                send_proxy_error(
                    &mut client,
                    "408 Request Timeout",
                    "retry",
                    "request header read timed out",
                );
                return;
            }
            HeadRead::Head { head, leftover } => (head, leftover),
        };
    let Ok(head_text) = std::str::from_utf8(&head) else {
        send_status_body(
            &mut client,
            "400 Bad Request",
            "request headers are not valid UTF-8",
        );
        return;
    };
    let mut lines = head_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        send_status_body(&mut client, "400 Bad Request", "missing HTTP request line");
        return;
    };
    let parts: Vec<&str> = request_line.split(' ').collect();
    let [method, request_target, version] = parts.as_slice() else {
        send_status_body(
            &mut client,
            "400 Bad Request",
            "malformed HTTP request line",
        );
        return;
    };
    if *version != "HTTP/1.1" {
        if version.starts_with("HTTP/") {
            send_status_body(
                &mut client,
                "505 HTTP Version Not Supported",
                "host proxy requires HTTP/1.1; HTTP/1.0 is not supported",
            );
        } else {
            send_status_body(&mut client, "400 Bad Request", "invalid HTTP version");
        }
        return;
    }
    if !is_valid_method(method) {
        send_status_body(&mut client, "400 Bad Request", "invalid HTTP method token");
        return;
    }
    if *method != "POST" || *request_target != target.expected_path {
        send_status_body(
            &mut client,
            "403 Forbidden",
            &format!("host proxy only permits POST {}", target.expected_path),
        );
        return;
    }
    let headers: Vec<&str> = lines.collect();
    let Ok(ForwardHeaders {
        headers: forwarded_headers,
        framing,
    }) = parse_forward_headers(&headers)
    else {
        send_status_body(
            &mut client,
            "400 Bad Request",
            "malformed HTTP request headers",
        );
        return;
    };
    let raw_body =
        match read_request_body(&mut client, &leftover, framing, upstream.timeout, shutdown) {
            Ok(body) => body,
            Err(BodyReadError::BadRequest) => {
                if shutdown.load(Ordering::Relaxed) {
                    return;
                }
                send_status_body(
                    &mut client,
                    "400 Bad Request",
                    "malformed HTTP request body",
                );
                return;
            }
            Err(BodyReadError::TooLarge) => {
                send_status_body(
                    &mut client,
                    "413 Payload Too Large",
                    "request body exceeds 64 MiB limit",
                );
                return;
            }
            Err(BodyReadError::Timeout) => {
                send_proxy_error(
                    &mut client,
                    "408 Request Timeout",
                    "retry",
                    "request body read timed out",
                );
                return;
            }
        };
    let body = if let Some(ledger) = upstream.ledger.as_ref() {
        match normalize_agent_request_body(
            target.provider,
            ledger.authoritative_builtin(),
            raw_body,
        ) {
            Ok(normalized) => normalized,
            Err(reason) => {
                send_status_body(&mut client, "400 Bad Request", reason);
                return;
            }
        }
    } else {
        raw_body
    };
    let _ = client.set_read_timeout(None);
    let token = match host_auth_token(&upstream.http, &target) {
        Ok(token) => token,
        Err(AuthError::Fatal(message)) => {
            send_proxy_error(&mut client, "401 Unauthorized", "fatal", &message);
            return;
        }
        Err(AuthError::Connection(message)) => {
            send_proxy_error(&mut client, "502 Bad Gateway", "connection", &message);
            return;
        }
        Err(AuthError::Retry(message)) => {
            send_proxy_error(&mut client, "503 Service Unavailable", "retry", &message);
            return;
        }
    };
    let mut request = upstream.http.post(&target.upstream_url);
    request = match target.provider {
        Provider::Anthropic => request.header("x-api-key", &token),
        Provider::OpenAiResponses | Provider::OpenRouter => {
            request.header("Authorization", format!("Bearer {token}"))
        }
    };
    for (name, value) in forwarded_headers {
        request = request.header(name, value);
    }
    let response = match request.send(&body[..]) {
        Ok(response) => response,
        Err(error) => {
            match classify_transport_error(
                &format!("the request to {} failed", target.upstream_url),
                error,
            ) {
                AuthError::Connection(message) => {
                    send_proxy_error(&mut client, "502 Bad Gateway", "connection", &message);
                }
                AuthError::Retry(message) => {
                    send_proxy_error(&mut client, "503 Service Unavailable", "retry", &message);
                }
                AuthError::Fatal(message) => {
                    send_proxy_error(&mut client, "401 Unauthorized", "fatal", &message);
                }
            }
            return;
        }
    };
    stream_upstream_response(
        &mut client,
        response,
        target.provider,
        upstream.ledger.as_ref(),
        generation,
        shutdown,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn socket_access_path_handles_sun_path_limit_for_max_endpoint_name() {
        let base = create_private_directory().expect("create base dir");
        let _guard = TempDir(base.clone());
        let nested = base.join("long-parent-directory-exceeding-normal-prefix");
        std::fs::create_dir_all(&nested).expect("create nested dir");
        let max_name = "a".repeat(64);
        let socket_path = nested.join(format!("judge-{max_name}.sock"));
        assert!(
            socket_path.as_os_str().as_encoded_bytes().len() >= UNIX_SUN_PATH_LIMIT,
            "test path should exceed sun_path limit: {}",
            socket_path.display()
        );
        let (_dir_bind, bind_path) =
            socket_access_path(&nested, &socket_path).expect("bind access path");
        assert!(
            bind_path.starts_with("/proc/self/fd/"),
            "expected /proc/self/fd fallback, got {}",
            bind_path.display()
        );
        let listener = UnixListener::bind(&bind_path).expect("bind long unix socket");
        let (_dir_conn, connect_path) =
            socket_access_path(&nested, &socket_path).expect("connect access path");
        let _client = UnixStream::connect(&connect_path).expect("connect long unix socket");
        let _accepted = listener.accept().expect("accept long unix socket");
    }

    #[test]
    fn read_head_and_body_handle_max_duration_timeout_without_overflow() {
        let (mut client, mut server) = UnixStream::pair().expect("unix stream pair");
        let payload = b"POST /responses HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello";
        client.write_all(payload).expect("write request");
        client.shutdown(Shutdown::Write).expect("shutdown write");
        let huge = Duration::from_secs(u64::MAX);
        let shutdown = AtomicBool::new(false);
        let (head, leftover) = match read_request_head_with_timeout(&mut server, huge, &shutdown) {
            HeadRead::Head { head, leftover } => (head, leftover),
            _ => panic!("expected complete request head"),
        };
        assert_eq!(head, b"POST /responses HTTP/1.1\r\nContent-Length: 5");
        let body = read_request_body(
            &mut server,
            &leftover,
            BodyFraming::ContentLength(5),
            huge,
            &shutdown,
        );
        assert!(matches!(body, Ok(ref bytes) if bytes == b"hello"));
    }

    #[test]
    fn effective_upstream_timeout_omits_near_instant_max_and_keeps_normal_timeouts() {
        assert_eq!(
            effective_upstream_timeout(Duration::from_secs(DEFAULT_UPSTREAM_TIMEOUT_SECONDS)),
            Some(Duration::from_secs(DEFAULT_UPSTREAM_TIMEOUT_SECONDS))
        );
        assert_eq!(
            effective_upstream_timeout(Duration::from_secs(u64::MAX)),
            None
        );
        let mut lo: u64 = 0;
        let mut hi: u64 = u64::MAX;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if Instant::now()
                .checked_add(Duration::from_secs(mid))
                .is_some()
            {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let near_boundary = Duration::from_secs(lo.saturating_sub(2));
        assert!(Instant::now().checked_add(near_boundary).is_some());
        assert_eq!(effective_upstream_timeout(near_boundary), None);
    }
}
