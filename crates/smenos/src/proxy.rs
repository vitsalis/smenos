use crate::config::{
    Config, JudgeProxy, NativeRunner, Provider, SandboxMode, duration_fits_instant,
    is_valid_judge_proxy_name,
};
use crate::fs_safe::proc_fd_child_path;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{Ipv6Addr, Shutdown};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const PROXY_SOCKET_INSIDE: &str = "/run/smenos-proxy.sock";
pub const JUDGE_PROXY_DIR_INSIDE: &str = "/run/smenos-proxy";
const OPENAI_AUTH_BASE_DEFAULT: &str = "https://auth.openai.com";
const OPENAI_REFRESH_RESOURCE: &str = "https://api.openai.com/v1";
const REFRESH_WITHIN_SECONDS: u64 = 300;
const PRIVATE_FILE_MODE: u32 = 0o600;
const PROXY_DIR_PREFIX: &str = "smenos-proxy";
const SOCKET_DIR_MODE: u32 = 0o700;
const SOCKET_FILE_MODE: u32 = 0o600;
const UNIX_SUN_PATH_LIMIT: usize = 107;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_UPSTREAM_TIMEOUT_SECONDS: u64 = 600;
const MAX_CONNECTIONS_PER_AGENT: usize = 64;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_REQUEST_BODY_BYTES: u64 = 64 * 1024 * 1024;
const HEADER_END: &[u8] = b"\r\n\r\n";
const DEFAULT_HTTP_PORT: u16 = 80;
const DEFAULT_HTTPS_PORT: u16 = 443;
const MAX_CHUNK_LINE_BYTES: usize = 1024;
const PROXY_ERROR_HEADER: &str = "X-Smenos-Proxy-Error";

static PROXY_COUNTER: AtomicU64 = AtomicU64::new(0);

struct AgentUpstream {
    provider: Provider,
    expected_path: &'static str,
    upstream_url: String,
    auth_base: String,
    auth_file: RwLock<PathBuf>,
    timeout: Duration,
}

pub struct Proxy {
    directory: PathBuf,
    sockets: Vec<PathBuf>,
    agent_upstreams: Vec<Arc<AgentUpstream>>,
    judge_sockets: BTreeMap<String, PathBuf>,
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
    active: Arc<AtomicUsize>,
}

impl ConnectionSlot {
    fn try_acquire(active: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        let mut current = active.load(Ordering::Relaxed);
        loop {
            if current >= limit {
                return None;
            }
            match active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(Self {
                        active: Arc::clone(active),
                    });
                }
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn has_invalid_url_bytes(value: &str) -> bool {
    value.bytes().any(|byte| byte <= 0x20 || byte == 0x7f)
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.starts_with('.') || host.starts_with('-') || host.ends_with('-') {
        return false;
    }
    if host.contains("..") {
        return false;
    }
    host.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-')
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

fn is_valid_bearer_token(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn parse_port(raw: &str) -> Result<u16, String> {
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("invalid port {raw:?}"));
    }
    raw.parse::<u16>()
        .map_err(|_| format!("port {raw:?} is out of range 1..=65535"))
}

fn validate_authority(authority: &str, default_port: Option<u16>) -> Result<(), String> {
    if authority.is_empty() {
        return Err("missing host".to_owned());
    }
    if authority.contains('@') {
        return Err("userinfo in URL is not allowed".to_owned());
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((ipv6_raw, suffix)) = rest.split_once(']') else {
            return Err("unclosed IPv6 bracket in host".to_owned());
        };
        let _: Ipv6Addr = ipv6_raw
            .parse()
            .map_err(|_| format!("invalid IPv6 host {ipv6_raw:?}"))?;
        if suffix.is_empty() {
            let _ = default_port.ok_or_else(|| "missing port".to_owned())?;
        } else if let Some(port_raw) = suffix.strip_prefix(':') {
            let _ = parse_port(port_raw)?;
        } else {
            return Err(format!("unexpected text after IPv6 host: {suffix:?}"));
        }
        return Ok(());
    }
    if authority.contains('[') || authority.contains(']') {
        return Err("unexpected bracket in host".to_owned());
    }
    let host_raw = match authority.split_once(':') {
        Some((host_part, port_part)) => {
            if port_part.contains(':') {
                return Err("IPv6 host must be enclosed in brackets".to_owned());
            }
            let _ = parse_port(port_part)?;
            host_part
        }
        None => {
            let _ = default_port.ok_or_else(|| "missing port".to_owned())?;
            authority
        }
    };
    if !is_valid_hostname(host_raw) {
        return Err(format!("invalid host {host_raw:?}"));
    }
    Ok(())
}

pub fn validate_base_url(raw: &str) -> Result<(), String> {
    if has_invalid_url_bytes(raw) {
        return Err("URL contains whitespace or control characters".to_owned());
    }
    let Some((scheme_raw, rest)) = raw.split_once("://") else {
        return Err("URL must start with http:// or https://".to_owned());
    };
    let default_port = match scheme_raw.to_ascii_lowercase().as_str() {
        "http" => DEFAULT_HTTP_PORT,
        "https" => DEFAULT_HTTPS_PORT,
        _ => {
            return Err(format!(
                "unsupported URL scheme {scheme_raw:?}; use http or https"
            ));
        }
    };
    if rest.contains('?') || rest.contains('#') {
        return Err("base URL must not contain a query string or fragment".to_owned());
    }
    let split_at = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..split_at];
    validate_authority(authority, Some(default_port))
}

fn provider_endpoint_path(provider: Provider) -> &'static str {
    match provider {
        Provider::OpenAiResponses => "/responses",
        Provider::Anthropic => "/messages",
        Provider::OpenRouter => "/chat/completions",
    }
}

fn agent_upstream(config: &Config, native: &NativeRunner<'_>) -> Result<AgentUpstream, String> {
    let provider = native.provider;
    let api_base = native.api_base;
    validate_base_url(api_base)?;
    let expected_path = provider_endpoint_path(provider);
    let upstream_url = format!("{}{expected_path}", api_base.trim_end_matches('/'));
    let auth_base = native
        .auth_base
        .unwrap_or(OPENAI_AUTH_BASE_DEFAULT)
        .to_owned();
    if provider == Provider::OpenAiResponses {
        validate_base_url(&auth_base)?;
    }
    let timeout_seconds = config
        .agent
        .get("model_call_seconds_max")
        .and_then(Value::as_u64)
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT_UPSTREAM_TIMEOUT_SECONDS);
    Ok(AgentUpstream {
        provider,
        expected_path,
        upstream_url,
        auth_base,
        auth_file: RwLock::new(native.auth_file.to_path_buf()),
        timeout: Duration::from_secs(timeout_seconds),
    })
}

fn judge_upstream(
    judge_proxy: &JudgeProxy,
    judge_time_limit_seconds: u64,
) -> Result<AgentUpstream, String> {
    let provider = judge_proxy.provider;
    let api_base = &judge_proxy.api_base;
    validate_base_url(api_base)?;
    let expected_path = provider_endpoint_path(provider);
    let upstream_url = format!("{}{expected_path}", api_base.trim_end_matches('/'));
    let auth_base = judge_proxy
        .auth_base
        .as_deref()
        .unwrap_or(OPENAI_AUTH_BASE_DEFAULT)
        .to_owned();
    if provider == Provider::OpenAiResponses {
        validate_base_url(&auth_base)?;
    }
    let timeout_seconds = judge_proxy
        .timeout_seconds
        .unwrap_or(judge_time_limit_seconds);
    assert!(
        timeout_seconds > 0,
        "validated judge proxy timeout is above zero"
    );
    Ok(AgentUpstream {
        provider,
        expected_path,
        upstream_url,
        auth_base,
        auth_file: RwLock::new(judge_proxy.auth_file.clone()),
        timeout: Duration::from_secs(timeout_seconds),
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
    ) -> Result<Self, String> {
        let start_agents = include_agents && config.sandbox == SandboxMode::Bwrap;
        assert!(
            start_agents || config.judge_proxy.is_some(),
            "proxy is started only for sandboxed agents or judge_proxy"
        );
        let directory = create_private_directory()?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let mut proxy = Self {
            directory,
            sockets: Vec::new(),
            agent_upstreams: Vec::new(),
            judge_sockets: BTreeMap::new(),
            shutdown,
            threads: Vec::new(),
        };
        if start_agents {
            proxy.sockets.reserve(config.agents as usize);
            proxy.agent_upstreams.reserve(config.agents as usize);
            for agent in 1..=config.agents {
                let native = config.runner_for_agent(agent);
                let upstream = Arc::new(agent_upstream(config, &native)?);
                let socket_path =
                    proxy.spawn_listener(&format!("{agent}.sock"), Arc::clone(&upstream))?;
                proxy.sockets.push(socket_path);
                proxy.agent_upstreams.push(upstream);
            }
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

    pub fn socket_for_agent(&self, agent: u32) -> &Path {
        assert!(
            agent >= 1 && agent as usize <= self.sockets.len(),
            "agent {agent} is out of range 1..={}",
            self.sockets.len()
        );
        &self.sockets[agent as usize - 1]
    }

    pub fn update_agent_auth_file(&self, agent: u32, auth_file: PathBuf) {
        assert!(
            agent >= 1 && agent as usize <= self.agent_upstreams.len(),
            "agent {agent} is out of range 1..={}",
            self.agent_upstreams.len()
        );
        let mut guard = match self.agent_upstreams[agent as usize - 1].auth_file.write() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *guard = auth_file;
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
    let active = Arc::new(AtomicUsize::new(0));
    for incoming in listener.incoming() {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(mut stream) = incoming else {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            continue;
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
        if std::thread::Builder::new()
            .spawn(move || {
                let _slot = slot;
                handle_client(stream, &upstream);
            })
            .is_err()
            && let Some(mut fallback) = fallback
        {
            send_proxy_error(
                &mut fallback,
                "503 Service Unavailable",
                "retry",
                "host proxy could not start worker thread",
            );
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

fn send_status(stream: &mut UnixStream, status: &str) {
    let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    if stream.write_all(response.as_bytes()).is_ok() && stream.flush().is_ok() {
        close_gracefully(stream);
    } else {
        let _ = stream.shutdown(Shutdown::Both);
    }
}

fn send_proxy_error(stream: &mut UnixStream, status: &str, kind: &str, body: &str) {
    let bytes = body.as_bytes();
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

fn read_request_head_with_timeout(stream: &mut UnixStream, timeout: Duration) -> HeadRead {
    let deadline = Instant::now().checked_add(timeout);
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(deadline) = deadline {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return HeadRead::Timeout;
            };
            if remaining.is_zero() {
                return HeadRead::Timeout;
            }
            let _ = stream.set_read_timeout(Some(remaining));
        } else {
            let _ = stream.set_read_timeout(None);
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
                return HeadRead::Timeout;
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
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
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
                }
                let _ = self.stream.set_read_timeout(Some(remaining));
            } else {
                let _ = self.stream.set_read_timeout(None);
            }
            match self.stream.read(buf) {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    return Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "request body timed out",
                    ));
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
) -> Result<Vec<u8>, BodyReadError> {
    let deadline = Instant::now().checked_add(timeout);
    let reader = DeadlineReader {
        stream: client,
        deadline,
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

pub(crate) enum AuthError {
    Connection(String),
    Retry(String),
    Fatal(String),
}

struct OpenAiLogin {
    fields: Map<String, Value>,
    access_token: String,
    refresh_token: String,
    client_id: String,
    expires_at: u64,
}

enum OpenAiCredential {
    ApiKey(String),
    OAuth(OpenAiLogin),
}

fn unix_seconds() -> u64 {
    let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        unreachable!("the clock is after 1970");
    };
    since.as_secs()
}

fn private_write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    match std::fs::remove_file(&temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot remove {}: {error}", temporary.display())),
    }
    let written = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(PRIVATE_FILE_MODE)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    written.map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn validate_static_token_fields(
    path: &Path,
    fields: &Map<String, Value>,
    key: &str,
) -> Result<String, String> {
    let wrong = |what: &str| {
        format!(
            "the login file {} {what}; it must be a JSON object with a non-empty string {key} (and optional integer expires_at in unix seconds)",
            path.display()
        )
    };
    let token = fields
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| is_valid_bearer_token(value))
        .map(str::to_owned)
        .ok_or_else(|| wrong(&format!("has no valid non-empty string {key}")))?;
    match fields.get("expires_at") {
        None | Some(Value::Null) => {}
        Some(value) => {
            let expires_at = value
                .as_u64()
                .ok_or_else(|| wrong("has a non-integer expires_at"))?;
            if expires_at <= unix_seconds() {
                return Err(format!(
                    "the login in {} has expired; sign in again",
                    path.display()
                ));
            }
        }
    }
    Ok(token)
}

fn static_token_read(path: &Path, key: &str) -> Result<String, String> {
    let wrong = |what: &str| {
        format!(
            "the login file {} {what}; it must be a JSON object with a non-empty string {key} (and optional integer expires_at in unix seconds)",
            path.display()
        )
    };
    let bytes = std::fs::read(path).map_err(|error| wrong(&format!("cannot be read: {error}")))?;
    let fields: Map<String, Value> =
        serde_json::from_slice(&bytes).map_err(|_| wrong("is not a JSON object"))?;
    validate_static_token_fields(path, &fields, key)
}

fn openai_credential_read(path: &Path) -> Result<OpenAiCredential, String> {
    let wrong = |what: &str| {
        format!(
            "the login file {} {what}; it must be a JSON object with api_key or with access_token, refresh_token, client_id and expires_at (unix seconds)",
            path.display()
        )
    };
    let bytes = std::fs::read(path).map_err(|error| wrong(&format!("cannot be read: {error}")))?;
    let fields: Map<String, Value> =
        serde_json::from_slice(&bytes).map_err(|_| wrong("is not a JSON object"))?;
    let has_api_key = fields.contains_key("api_key");
    let has_oauth = fields.contains_key("access_token")
        || fields.contains_key("refresh_token")
        || fields.contains_key("client_id");
    if has_api_key && has_oauth {
        return Err(format!(
            "the login file {} mixes api_key with OAuth fields (access_token, refresh_token, client_id); keep only api_key or only OAuth credentials",
            path.display()
        ));
    }
    if has_api_key {
        return validate_static_token_fields(path, &fields, "api_key")
            .map(OpenAiCredential::ApiKey);
    }
    let text = |name: &str| {
        fields
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| wrong(&format!("has no string {name}")))
    };
    let access_token = text("access_token")?;
    if !is_valid_bearer_token(&access_token) {
        return Err(wrong("has no valid non-empty string access_token"));
    }
    Ok(OpenAiCredential::OAuth(OpenAiLogin {
        access_token,
        refresh_token: text("refresh_token")?,
        client_id: text("client_id")?,
        expires_at: fields
            .get("expires_at")
            .and_then(Value::as_u64)
            .ok_or_else(|| wrong("has no integer expires_at"))?,
        fields,
    }))
}

fn fresh(login: &OpenAiLogin) -> bool {
    login.expires_at > unix_seconds().saturating_add(REFRESH_WITHIN_SECONDS)
}

fn classify_ureq_error(what: &str, error: ureq::Error) -> AuthError {
    let reason = format!("{what}: {error}");
    match error {
        ureq::Error::Io(_) | ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => {
            AuthError::Connection(reason)
        }
        _ => AuthError::Retry(reason),
    }
}

fn refresh_openai(
    http: &ureq::Agent,
    auth_base: &str,
    auth_file: &Path,
    mut login: OpenAiLogin,
) -> Result<String, AuthError> {
    let url = format!(
        "{}/api/accounts/oauth/token",
        auth_base.trim_end_matches('/')
    );
    let response = http
        .post(&url)
        .send_form([
            ("grant_type", "refresh_token"),
            ("client_id", login.client_id.as_str()),
            ("refresh_token", login.refresh_token.as_str()),
            ("resource", OPENAI_REFRESH_RESOURCE),
        ])
        .map_err(|error| {
            classify_ureq_error(&format!("the login refresh at {url} failed"), error)
        })?;
    let status = response.status().as_u16();
    if status == 429 || status >= 500 {
        return Err(AuthError::Retry(format!(
            "the login refresh at {url} answered {status}"
        )));
    }
    if status != 200 {
        return Err(AuthError::Fatal(format!(
            "the login refresh at {url} was refused with status {status}; log in again"
        )));
    }
    let wrong = || {
        AuthError::Fatal(format!(
            "the login refresh at {url} did not answer with access_token, refresh_token and expires_in"
        ))
    };
    let body = response.into_body().read_to_string().map_err(|_| wrong())?;
    let answer: Value = serde_json::from_str(&body).map_err(|_| wrong())?;
    let (Some(access_token), Some(refresh_token), Some(expires_in)) = (
        answer["access_token"]
            .as_str()
            .filter(|value| is_valid_bearer_token(value)),
        answer["refresh_token"]
            .as_str()
            .filter(|value| !value.is_empty()),
        answer["expires_in"].as_u64().filter(|value| *value > 0),
    ) else {
        return Err(wrong());
    };
    let expires_at = unix_seconds().checked_add(expires_in).ok_or_else(wrong)?;
    login
        .fields
        .insert("access_token".to_owned(), json!(access_token));
    login
        .fields
        .insert("refresh_token".to_owned(), json!(refresh_token));
    login
        .fields
        .insert("expires_at".to_owned(), json!(expires_at));
    let Ok(bytes) = serde_json::to_vec(&login.fields) else {
        unreachable!("a JSON object serializes");
    };
    private_write_atomic(auth_file, &bytes).map_err(AuthError::Fatal)?;
    Ok(access_token.to_owned())
}

pub(crate) fn resolve_host_auth_token(
    http: &ureq::Agent,
    provider: Provider,
    auth_base: Option<&str>,
    auth_file: &Path,
) -> Result<String, AuthError> {
    match provider {
        Provider::Anthropic | Provider::OpenRouter => {
            return static_token_read(auth_file, "api_key").map_err(AuthError::Fatal);
        }
        Provider::OpenAiResponses => {}
    }
    match openai_credential_read(auth_file).map_err(AuthError::Fatal)? {
        OpenAiCredential::ApiKey(key) => return Ok(key),
        OpenAiCredential::OAuth(login) if fresh(&login) => return Ok(login.access_token),
        OpenAiCredential::OAuth(_) => {}
    }
    let mut lock_path = auth_file.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&lock_path)
        .and_then(|lock| {
            lock.lock()?;
            Ok(lock)
        })
        .map_err(|error| {
            AuthError::Fatal(format!("cannot lock {}: {error}", lock_path.display()))
        })?;
    let login = match openai_credential_read(auth_file).map_err(AuthError::Fatal)? {
        OpenAiCredential::ApiKey(key) => return Ok(key),
        OpenAiCredential::OAuth(login) if fresh(&login) => return Ok(login.access_token),
        OpenAiCredential::OAuth(login) => login,
    };
    let resolved_auth_base = auth_base.unwrap_or(OPENAI_AUTH_BASE_DEFAULT);
    let refreshed = refresh_openai(http, resolved_auth_base, auth_file, login)?;
    drop(lock);
    Ok(refreshed)
}

fn host_auth_token(http: &ureq::Agent, upstream: &AgentUpstream) -> Result<String, AuthError> {
    let auth_file = match upstream.auth_file.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    resolve_host_auth_token(
        http,
        upstream.provider,
        Some(&upstream.auth_base),
        &auth_file,
    )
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

fn stream_upstream_response(client: &mut UnixStream, response: ureq::http::Response<ureq::Body>) {
    let _ = client.set_write_timeout(Some(HEADER_READ_TIMEOUT));
    let status = response.status();
    let reason = status.canonical_reason().unwrap_or("");
    let mut head = format!("HTTP/1.1 {} {reason}\r\n", status.as_u16());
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
    if client.write_all(head.as_bytes()).is_err() || client.flush().is_err() {
        let _ = client.shutdown(Shutdown::Both);
        return;
    }
    let mut reader = response.into_body().into_reader();
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                let _ = client.write_all(b"0\r\n\r\n");
                let _ = client.flush();
                let _ = client.shutdown(Shutdown::Both);
                return;
            }
            Ok(count) => {
                let prefix = format!("{count:x}\r\n");
                if client.write_all(prefix.as_bytes()).is_err()
                    || client.write_all(&buf[..count]).is_err()
                    || client.write_all(b"\r\n").is_err()
                    || client.flush().is_err()
                {
                    let _ = client.shutdown(Shutdown::Both);
                    return;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = client.shutdown(Shutdown::Both);
                return;
            }
        }
    }
}

fn effective_upstream_timeout(timeout: Duration) -> Option<Duration> {
    duration_fits_instant(timeout).then_some(timeout)
}

fn handle_client(mut client: UnixStream, upstream: &AgentUpstream) {
    let (head, leftover) = match read_request_head_with_timeout(&mut client, HEADER_READ_TIMEOUT) {
        HeadRead::Closed => return,
        HeadRead::TooLarge => {
            send_status(&mut client, "431 Request Header Fields Too Large");
            return;
        }
        HeadRead::BadRequest => {
            send_status(&mut client, "400 Bad Request");
            return;
        }
        HeadRead::Timeout => {
            send_status(&mut client, "408 Request Timeout");
            return;
        }
        HeadRead::Head { head, leftover } => (head, leftover),
    };
    let Ok(head_text) = std::str::from_utf8(&head) else {
        send_status(&mut client, "400 Bad Request");
        return;
    };
    let mut lines = head_text.split("\r\n");
    let Some(request_line) = lines.next() else {
        send_status(&mut client, "400 Bad Request");
        return;
    };
    let parts: Vec<&str> = request_line.split(' ').collect();
    let [method, target, version] = parts.as_slice() else {
        send_status(&mut client, "400 Bad Request");
        return;
    };
    if *version != "HTTP/1.1" && *version != "HTTP/1.0" {
        send_status(&mut client, "400 Bad Request");
        return;
    }
    if !is_valid_method(method) {
        send_status(&mut client, "400 Bad Request");
        return;
    }
    if *method != "POST" || *target != upstream.expected_path {
        send_status(&mut client, "403 Forbidden");
        return;
    }
    let headers: Vec<&str> = lines.collect();
    let Ok(ForwardHeaders {
        headers: forwarded_headers,
        framing,
    }) = parse_forward_headers(&headers)
    else {
        send_status(&mut client, "400 Bad Request");
        return;
    };
    let body = match read_request_body(&mut client, &leftover, framing, upstream.timeout) {
        Ok(body) => body,
        Err(BodyReadError::BadRequest) => {
            send_status(&mut client, "400 Bad Request");
            return;
        }
        Err(BodyReadError::TooLarge) => {
            send_status(&mut client, "413 Payload Too Large");
            return;
        }
        Err(BodyReadError::Timeout) => {
            send_status(&mut client, "408 Request Timeout");
            return;
        }
    };
    let _ = client.set_read_timeout(None);
    let upstream_timeout = effective_upstream_timeout(upstream.timeout);
    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .timeout_connect(Some(UPSTREAM_CONNECT_TIMEOUT))
            .timeout_global(upstream_timeout)
            .build(),
    );
    let token = match host_auth_token(&http, upstream) {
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
    let mut request = http.post(&upstream.upstream_url);
    request = match upstream.provider {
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
            match classify_ureq_error(
                &format!("the request to {} failed", upstream.upstream_url),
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
    stream_upstream_response(&mut client, response);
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
        let (head, leftover) = match read_request_head_with_timeout(&mut server, huge) {
            HeadRead::Head { head, leftover } => (head, leftover),
            _ => panic!("expected complete request head"),
        };
        assert_eq!(head, b"POST /responses HTTP/1.1\r\nContent-Length: 5");
        let body = read_request_body(&mut server, &leftover, BodyFraming::ContentLength(5), huge);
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
