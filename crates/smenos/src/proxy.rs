mod judge_guard;
mod metering;

use crate::config::{
    AgentSlot, Config, DEFAULT_MODEL_CALL_SECONDS_MAX, ModelSpec, Provider, duration_fits_instant,
};
use crate::spend::TokenCounts;
use agent::auth::{
    AuthError, classify_transport_error, resolve_token_for_proxy, validate_base_url,
};
use judge_guard::{
    BodyReadError, DeadlineReader, FinalizeJudgeRequest, ForwardHeaders, HEADER_END,
    InFlightAcquireError, JudgeSlotState, SharedJudgeState, find_header_end, is_valid_header_name,
    is_valid_header_value, is_valid_method, parse_forward_headers, read_request_body,
    send_json_status_body, send_proxy_error, send_status_body, should_forward_response_header,
    validate_and_normalize_judge_request_body,
};
use metering::{ResponseMeter, SlotUsageLedger, normalize_agent_request_body};
use std::fs::DirBuilder;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LockResult, Mutex, MutexGuard, PoisonError, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

pub const PROXY_SOCKET_INSIDE: &str = "/run/smenos-proxy.sock";
pub const JUDGE_USAGE_SLOT_NAME: &str = "judge";
pub const REFEREE_USAGE_SLOT_NAME: &str = "referee";
const PROXY_DIR_PREFIX: &str = "smenos-proxy";
const SOCKET_DIR_MODE: u32 = 0o700;
const SOCKET_FILE_MODE: u32 = 0o600;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_POLL_SLICE: Duration = Duration::from_millis(200);
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const DRAIN_SENTINEL_TIMEOUT: Duration = Duration::from_secs(1);
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(10);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const POST_DISCONNECT_DRAIN_BYTES_MAX: u64 = 32 * 1024 * 1024;
const ERROR_INSPECT_BYTES_MAX: usize = 64 * 1024;
const MAX_CONNECTIONS_PER_AGENT: usize = 64;
const MAX_HEADER_BYTES: usize = 16 * 1024;

static PROXY_COUNTER: AtomicU64 = AtomicU64::new(0);

fn recover_poison<T>(result: LockResult<T>) -> T {
    result.unwrap_or_else(PoisonError::into_inner)
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    recover_poison(mutex.lock())
}

#[derive(Clone)]
struct UpstreamTarget {
    provider: Provider,
    expected_path: &'static str,
    upstream_url: String,
    auth_file: PathBuf,
}

enum UpstreamRole {
    Agent(SlotUsageLedger),
    Judge(Arc<JudgeSlotState>),
}

struct AgentUpstream {
    target: RwLock<UpstreamTarget>,
    timeout: Duration,
    http: ureq::Agent,
    role: UpstreamRole,
}

pub struct Proxy {
    directory: PathBuf,
    sockets: Vec<PathBuf>,
    agent_upstreams: Vec<Arc<AgentUpstream>>,
    judge_slot_sockets: Vec<PathBuf>,
    judge_slots: Vec<Arc<JudgeSlotState>>,
    shared_judge: Option<Arc<SharedJudgeState>>,
    referee_slot_sockets: Vec<PathBuf>,
    referee_slots: Vec<Arc<JudgeSlotState>>,
    shared_referee: Option<Arc<SharedJudgeState>>,
    shutdown: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

struct ConnectionSlot {
    active: Arc<(Mutex<usize>, Condvar)>,
}

impl ConnectionSlot {
    fn try_acquire(active: &Arc<(Mutex<usize>, Condvar)>, limit: usize) -> Option<Self> {
        let (lock, _) = &**active;
        let mut guard = lock_or_recover(lock);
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
        let mut guard = lock_or_recover(lock);
        *guard = guard.saturating_sub(1);
        if *guard == 0 {
            cvar.notify_all();
        }
    }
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
    let upstream_timeout = duration_fits_instant(timeout).then_some(timeout);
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

fn agent_upstream(slot: &AgentSlot, ledger: SlotUsageLedger) -> Result<AgentUpstream, String> {
    let target = build_upstream_target(slot.provider, &slot.api_base, slot.auth_file.clone())?;
    let timeout = Duration::from_secs(DEFAULT_MODEL_CALL_SECONDS_MAX);
    Ok(AgentUpstream {
        target: RwLock::new(target),
        timeout,
        http: build_http_pool(timeout),
        role: UpstreamRole::Agent(ledger),
    })
}

fn judge_slot_upstream(
    spec: &ModelSpec,
    judge_time_limit_seconds: u64,
    slot: Arc<JudgeSlotState>,
) -> Result<AgentUpstream, String> {
    let target = build_upstream_target(spec.provider, &spec.api_base, spec.auth_file.clone())?;
    let timeout_seconds = spec.timeout_seconds.unwrap_or(judge_time_limit_seconds);
    assert!(
        timeout_seconds > 0,
        "validated judge model timeout is above zero"
    );
    let timeout = Duration::from_secs(timeout_seconds);
    Ok(AgentUpstream {
        target: RwLock::new(target),
        timeout,
        http: build_http_pool(timeout),
        role: UpstreamRole::Judge(slot),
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
    fn new_empty() -> Result<Self, String> {
        Ok(Self {
            directory: create_private_directory()?,
            sockets: Vec::new(),
            agent_upstreams: Vec::new(),
            judge_slot_sockets: Vec::new(),
            judge_slots: Vec::new(),
            shared_judge: None,
            referee_slot_sockets: Vec::new(),
            referee_slots: Vec::new(),
            shared_referee: None,
            shutdown: Arc::new(AtomicBool::new(false)),
            threads: Vec::new(),
        })
    }

    pub fn start(
        config: &Config,
        judge_model: Option<(&ModelSpec, u32, f64, u64)>,
        referee_model: Option<(&ModelSpec, usize, f64, u64)>,
        include_agents: bool,
        usage_dir: Option<PathBuf>,
        authoritative_builtin: bool,
    ) -> Result<Self, String> {
        assert!(
            include_agents || judge_model.is_some() || referee_model.is_some(),
            "proxy is started only for agent proxies, judge_model or referee_model"
        );
        let mut proxy = Self::new_empty()?;
        if include_agents {
            proxy.init_agent_slots(config, usage_dir.as_deref(), authoritative_builtin)?;
        }
        if let Some((spec, concurrency, judge_budget_dollars, judge_time_limit_seconds)) =
            judge_model
        {
            proxy.init_judge_slots(
                spec,
                concurrency,
                judge_budget_dollars,
                judge_time_limit_seconds,
                usage_dir.as_deref(),
            )?;
        }
        if let Some((spec, slot_count, referee_budget_dollars, referee_time_limit_seconds)) =
            referee_model
        {
            proxy.init_referee_slots(
                spec,
                slot_count,
                referee_budget_dollars,
                referee_time_limit_seconds,
                usage_dir.as_deref(),
            )?;
        }
        assert!(
            !proxy.threads.is_empty(),
            "started proxy has at least one listener"
        );
        Ok(proxy)
    }

    fn init_referee_slots(
        &mut self,
        spec: &ModelSpec,
        slot_count: usize,
        referee_budget_dollars: f64,
        referee_time_limit_seconds: u64,
        usage_dir: Option<&Path>,
    ) -> Result<(), String> {
        assert!(slot_count >= 1, "referee slot count must be at least 1");
        let shared_ledger = SlotUsageLedger::load(
            usage_dir,
            REFEREE_USAGE_SLOT_NAME,
            usage_dir.is_some(),
            false,
        )?;
        let shared = Arc::new(SharedJudgeState::new_with_label(
            shared_ledger,
            spec.prices.clone(),
            spec.model.clone(),
            referee_budget_dollars.max(0.0),
            "referee",
        ));
        self.referee_slot_sockets.reserve(slot_count);
        self.referee_slots.reserve(slot_count);
        for slot in 0..slot_count {
            let referee_slot = Arc::new(JudgeSlotState::new(Arc::clone(&shared)));
            let upstream = Arc::new(judge_slot_upstream(
                spec,
                referee_time_limit_seconds,
                Arc::clone(&referee_slot),
            )?);
            let socket_path =
                self.spawn_listener(&format!("referee-{slot}.sock"), Arc::clone(&upstream))?;
            self.referee_slot_sockets.push(socket_path);
            self.referee_slots.push(referee_slot);
        }
        self.shared_referee = Some(shared);
        Ok(())
    }

    pub fn start_judge_only(
        judge_model: &ModelSpec,
        concurrency: u32,
        judge_budget_dollars: f64,
        judge_time_limit_seconds: u64,
    ) -> Result<Self, String> {
        let mut proxy = Self::new_empty()?;
        proxy.init_judge_slots(
            judge_model,
            concurrency,
            judge_budget_dollars,
            judge_time_limit_seconds,
            None,
        )?;
        assert!(
            !proxy.threads.is_empty(),
            "started proxy has at least one listener"
        );
        Ok(proxy)
    }

    fn init_judge_slots(
        &mut self,
        spec: &ModelSpec,
        concurrency: u32,
        judge_budget_dollars: f64,
        judge_time_limit_seconds: u64,
        usage_dir: Option<&Path>,
    ) -> Result<(), String> {
        assert!(concurrency >= 1, "judge concurrency must be at least 1");
        assert!(
            judge_budget_dollars > 0.0,
            "judge_budget_dollars must be positive"
        );
        let shared_ledger =
            SlotUsageLedger::load(usage_dir, JUDGE_USAGE_SLOT_NAME, usage_dir.is_some(), false)?;
        let shared = Arc::new(SharedJudgeState::new(
            shared_ledger,
            spec.prices.clone(),
            spec.model.clone(),
            judge_budget_dollars,
        ));
        let count = concurrency as usize;
        self.judge_slot_sockets.reserve(count);
        self.judge_slots.reserve(count);
        for slot in 0..count {
            let judge_slot = Arc::new(JudgeSlotState::new(Arc::clone(&shared)));
            let upstream = Arc::new(judge_slot_upstream(
                spec,
                judge_time_limit_seconds,
                Arc::clone(&judge_slot),
            )?);
            let socket_path = self.spawn_listener(&format!("judge-{slot}.sock"), upstream)?;
            self.judge_slot_sockets.push(socket_path);
            self.judge_slots.push(judge_slot);
        }
        self.shared_judge = Some(shared);
        Ok(())
    }

    fn init_agent_slots(
        &mut self,
        config: &Config,
        usage_dir: Option<&Path>,
        authoritative_builtin: bool,
    ) -> Result<(), String> {
        let count = config.agents as usize;
        self.sockets.reserve(count);
        self.agent_upstreams.reserve(count);
        for agent in 1..=config.agents {
            let slot = config.slot(agent);
            let slot_name = agent.to_string();
            let ledger = SlotUsageLedger::load(
                usage_dir,
                &slot_name,
                authoritative_builtin,
                authoritative_builtin,
            )?;
            let upstream = Arc::new(agent_upstream(slot, ledger)?);
            let socket_path =
                self.spawn_listener(&format!("{agent}.sock"), Arc::clone(&upstream))?;
            self.sockets.push(socket_path);
            self.agent_upstreams.push(upstream);
        }
        Ok(())
    }

    fn spawn_listener(
        &mut self,
        file_name: &str,
        upstream: Arc<AgentUpstream>,
    ) -> Result<PathBuf, String> {
        let socket_path = self.directory.join(file_name);
        let listener = UnixListener::bind(&socket_path).map_err(|error| {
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
        let UpstreamRole::Agent(ledger) = &self.agent_upstreams[agent as usize - 1].role else {
            unreachable!("agent_upstreams entries always carry Agent role");
        };
        ledger.reset()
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
        *recover_poison(self.agent_upstreams[agent as usize - 1].target.write()) = next;
        Ok(())
    }

    pub fn judge_slot_count(&self) -> usize {
        self.judge_slot_sockets.len()
    }

    pub fn judge_slot_socket(&self, slot: usize) -> Option<&Path> {
        self.judge_slot_sockets.get(slot).map(PathBuf::as_path)
    }

    fn drain_socket_backlog(&self, socket_path: &Path) {
        if self.shutdown.load(Ordering::SeqCst) {
            return;
        }
        let Ok(mut sentinel) = UnixStream::connect(socket_path) else {
            return;
        };
        let _ = sentinel.set_read_timeout(Some(DRAIN_SENTINEL_TIMEOUT));
        let mut buf = [0u8; 1];
        let _ = sentinel.read(&mut buf);
    }

    fn drain_judge_slot_backlog(&self, slot: usize) {
        if let Some(socket_path) = self.judge_slot_sockets.get(slot) {
            self.drain_socket_backlog(socket_path);
        }
    }

    fn drain_referee_slot_backlog(&self, slot: usize) {
        if let Some(socket_path) = self.referee_slot_sockets.get(slot) {
            self.drain_socket_backlog(socket_path);
        }
    }

    pub fn begin_judge_slot_invocation(&self, slot: usize) -> u64 {
        let Some(js) = self.judge_slots.get(slot) else {
            return 0;
        };
        js.deactivate_active_invocation();
        self.drain_judge_slot_backlog(slot);
        js.begin_invocation()
    }

    pub fn end_judge_slot_invocation(&self, slot: usize, invocation_id: u64) {
        let Some(js) = self.judge_slots.get(slot) else {
            return;
        };
        if js.end_invocation(invocation_id) {
            self.drain_judge_slot_backlog(slot);
        }
    }

    pub fn judge_invocation_tokens(&self, slot: usize, invocation_id: u64) -> TokenCounts {
        self.judge_slots
            .get(slot)
            .map_or_else(TokenCounts::default, |js| {
                js.invocation_tokens(invocation_id)
            })
    }

    pub fn latest_judge_slot_tokens(&self, slot: usize) -> TokenCounts {
        self.judge_slots
            .get(slot)
            .map_or_else(TokenCounts::default, |js| js.latest_invocation_tokens())
    }

    pub fn judge_total_tokens(&self) -> TokenCounts {
        self.shared_judge
            .as_ref()
            .map_or_else(TokenCounts::default, |shared| shared.total_tokens())
    }

    pub fn judge_spent_dollars(&self) -> Result<f64, String> {
        match &self.shared_judge {
            Some(shared) => shared.spent_dollars(),
            None => Ok(0.0),
        }
    }

    pub fn take_judge_invocation_quota_error(
        &self,
        slot: usize,
        invocation_id: u64,
    ) -> Option<String> {
        self.judge_slots
            .get(slot)
            .and_then(|js| js.take_invocation_quota_error(invocation_id))
    }

    pub fn take_judge_invocation_metering_error(
        &self,
        slot: usize,
        invocation_id: u64,
    ) -> Option<String> {
        self.judge_slots
            .get(slot)
            .and_then(|js| js.take_invocation_metering_error(invocation_id))
    }

    pub fn judge_budget_exceeded(&self) -> bool {
        self.shared_judge
            .as_ref()
            .is_some_and(|shared| shared.is_budget_exceeded())
    }

    pub fn set_judge_budget_dollars(&self, budget_dollars: f64) {
        if let Some(shared) = &self.shared_judge {
            shared.set_budget_dollars(budget_dollars);
        }
    }

    pub fn referee_slot_socket(&self, slot: usize) -> Option<&Path> {
        self.referee_slot_sockets.get(slot).map(PathBuf::as_path)
    }

    pub fn begin_referee_slot_invocation(&self, slot: usize) -> u64 {
        let Some(js) = self.referee_slots.get(slot) else {
            return 0;
        };
        js.deactivate_active_invocation();
        self.drain_referee_slot_backlog(slot);
        js.begin_invocation()
    }

    pub fn referee_invocation_tokens(&self, slot: usize, invocation_id: u64) -> TokenCounts {
        self.referee_slots
            .get(slot)
            .map_or_else(TokenCounts::default, |js| {
                js.invocation_tokens(invocation_id)
            })
    }

    pub fn referee_spent_dollars(&self) -> Result<Option<f64>, String> {
        match &self.shared_referee {
            Some(shared) => shared.spent_dollars().map(Some),
            None => Ok(None),
        }
    }

    pub fn settle_referee_invocation(&self, slot: usize, invocation_id: u64) {
        if let Some(js) = self.referee_slots.get(slot) {
            js.settle_in_flight_for_invocation(invocation_id);
            if js.end_invocation(invocation_id) {
                self.drain_referee_slot_backlog(slot);
            }
        }
    }

    pub fn take_referee_invocation_quota_error(
        &self,
        slot: usize,
        invocation_id: u64,
    ) -> Option<String> {
        self.referee_slots
            .get(slot)
            .and_then(|js| js.take_invocation_quota_error(invocation_id))
    }

    pub fn take_referee_invocation_metering_error(
        &self,
        slot: usize,
        invocation_id: u64,
    ) -> Option<String> {
        self.referee_slots
            .get(slot)
            .and_then(|js| js.take_invocation_metering_error(invocation_id))
    }

    pub fn set_referee_budget_ceiling(&self, ceiling_dollars: f64) -> Result<(), String> {
        if let Some(shared) = &self.shared_referee {
            let _ = shared.spent_dollars()?;
            shared.set_budget_dollars(ceiling_dollars.max(0.0));
        }
        Ok(())
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = std::fs::set_permissions(
            &self.directory,
            std::fs::Permissions::from_mode(SOCKET_DIR_MODE),
        );
        for socket in self
            .sockets
            .iter()
            .chain(self.judge_slot_sockets.iter())
            .chain(self.referee_slot_sockets.iter())
        {
            let _ =
                std::fs::set_permissions(socket, std::fs::Permissions::from_mode(SOCKET_FILE_MODE));
            let _ = UnixStream::connect(socket);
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
        let _ = stream.set_write_timeout(Some(HEADER_READ_TIMEOUT));
        let judge_invocation_id = match &upstream.role {
            UpstreamRole::Judge(js) => {
                let id = js.active_invocation_id();
                if id == 0 {
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                id
            }
            UpstreamRole::Agent(_) => 0,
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
            handle_client(stream, &upstream, judge_invocation_id, &conn_shutdown);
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
        let guard = lock_or_recover(lock);
        !recover_poison(cvar.wait_timeout_while(guard, SHUTDOWN_JOIN_TIMEOUT, |count| *count > 0))
            .1
            .timed_out()
    };
    for handle in conn_handles {
        if all_finished || handle.is_finished() {
            let _ = handle.join();
        }
    }
}

enum HeadRead {
    Closed,
    Head { head: Vec<u8>, leftover: Vec<u8> },
    TooLarge,
    BadRequest,
    Timeout,
}

fn peer_is_alive(stream: &mut UnixStream) -> bool {
    loop {
        match stream.write(&[]) {
            Ok(_) => return true,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == ErrorKind::WouldBlock || error.kind() == ErrorKind::TimedOut =>
            {
                return true;
            }
            Err(_) => return false,
        }
    }
}

fn judge_request_live(
    client: &mut UnixStream,
    js: &JudgeSlotState,
    invocation_id: u64,
    shutdown: &AtomicBool,
) -> bool {
    !shutdown.load(Ordering::Relaxed)
        && js.is_invocation_active(invocation_id)
        && peer_is_alive(client)
}

fn read_request_head_with_timeout(
    stream: &mut UnixStream,
    timeout: Duration,
    shutdown: &AtomicBool,
    judge_cancel: Option<(&JudgeSlotState, u64)>,
) -> HeadRead {
    let mut reader = DeadlineReader::new(stream, timeout, shutdown, judge_cancel);
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => {
                return if buffer.is_empty() {
                    HeadRead::Closed
                } else {
                    HeadRead::BadRequest
                };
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
            Err(error) if error.kind() == ErrorKind::TimedOut => return HeadRead::Timeout,
            Err(_) => return HeadRead::Closed,
        }
    }
}

enum StreamMeterTarget<'a> {
    Agent {
        ledger: &'a SlotUsageLedger,
        generation: u64,
    },
    Judge {
        slot: &'a JudgeSlotState,
        invocation_id: u64,
        req_id: u64,
    },
}

fn stream_upstream_response(
    client: &mut UnixStream,
    response: ureq::http::Response<ureq::Body>,
    provider: Provider,
    meter_target: StreamMeterTarget<'_>,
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
    let is_2xx = (200..300).contains(&status_code);
    let mut meter = is_2xx.then(|| ResponseMeter::new(provider, content_type.as_deref()));
    let mut error_sample: Option<Vec<u8>> =
        (!is_2xx && matches!(meter_target, StreamMeterTarget::Judge { .. })).then(Vec::new);
    let finalize_tracking = |meter: Option<ResponseMeter>, err_buf: Option<Vec<u8>>| -> bool {
        let (saw_usage, final_delta) = match meter {
            Some(active_meter) => {
                let (fc, delta) = active_meter.finish_delta();
                (fc.is_some(), delta)
            }
            None => (false, None),
        };
        match meter_target {
            StreamMeterTarget::Agent { ledger, generation } => {
                final_delta.is_none_or(|(delta, peak)| {
                    ledger.record_with_peak(generation, delta, peak).is_ok()
                })
            }
            StreamMeterTarget::Judge {
                slot,
                invocation_id,
                req_id,
            } => slot
                .finalize_upstream_request(FinalizeJudgeRequest {
                    invocation_id,
                    req_id,
                    is_2xx,
                    saw_usage,
                    final_delta,
                    provider,
                    status_code,
                    error_bytes: err_buf.as_deref(),
                })
                .is_ok(),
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
    let mut persist_failed = false;
    let mut post_disconnect_drained: u64 = 0;
    if client.write_all(head.as_bytes()).is_err() || client.flush().is_err() {
        let _ = client.shutdown(Shutdown::Both);
        if meter.is_none() && error_sample.is_none() {
            return;
        }
        client_alive = false;
    }
    let mut reader = response.into_body().into_reader();
    let mut buf = [0u8; 4096];
    loop {
        if shutdown.load(Ordering::Relaxed) {
            let _ = finalize_tracking(meter, error_sample);
            if client_alive {
                let _ = client.shutdown(Shutdown::Both);
            }
            return;
        }
        match reader.read(&mut buf) {
            Ok(0) => {
                if !finalize_tracking(meter, error_sample) {
                    persist_failed = true;
                }
                if client_alive {
                    if !persist_failed {
                        let _ = client.write_all(b"0\r\n\r\n");
                        let _ = client.flush();
                    }
                    let _ = client.shutdown(Shutdown::Both);
                }
                return;
            }
            Ok(count) => {
                let delta = meter
                    .as_mut()
                    .and_then(|active_meter| active_meter.feed_delta(&buf[..count]));
                let chunk_persisted = match meter_target {
                    StreamMeterTarget::Agent { ledger, generation } => {
                        delta.is_none_or(|(d, peak)| {
                            ledger.record_with_peak(generation, d, peak).is_ok()
                        })
                    }
                    StreamMeterTarget::Judge {
                        slot,
                        invocation_id,
                        req_id,
                    } => slot
                        .on_response_chunk(invocation_id, req_id, count, delta)
                        .is_ok(),
                };
                if !chunk_persisted {
                    persist_failed = true;
                }
                if persist_failed && client_alive {
                    let _ = client.shutdown(Shutdown::Both);
                    client_alive = false;
                }
                if let Some(sample) = error_sample.as_mut()
                    && sample.len() < ERROR_INSPECT_BYTES_MAX
                {
                    let take = (ERROR_INSPECT_BYTES_MAX - sample.len()).min(count);
                    sample.extend_from_slice(&buf[..take]);
                }
                if client_alive {
                    let prefix = format!("{count:x}\r\n");
                    if client.write_all(prefix.as_bytes()).is_err()
                        || client.write_all(&buf[..count]).is_err()
                        || client.write_all(b"\r\n").is_err()
                        || client.flush().is_err()
                    {
                        let _ = client.shutdown(Shutdown::Both);
                        if meter.is_none() && error_sample.is_none() {
                            return;
                        }
                        client_alive = false;
                    }
                } else {
                    post_disconnect_drained = post_disconnect_drained.saturating_add(count as u64);
                    if post_disconnect_drained >= POST_DISCONNECT_DRAIN_BYTES_MAX {
                        let _ = finalize_tracking(meter, error_sample);
                        return;
                    }
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = finalize_tracking(meter, error_sample);
                if client_alive {
                    let _ = client.shutdown(Shutdown::Both);
                }
                return;
            }
        }
    }
}

fn send_auth_error(client: &mut UnixStream, error: AuthError) {
    let (status, kind, message) = match error {
        AuthError::Fatal(msg) => ("401 Unauthorized", "fatal", msg),
        AuthError::Connection(msg) => ("502 Bad Gateway", "connection", msg),
        AuthError::Retry(msg) => ("503 Service Unavailable", "retry", msg),
    };
    send_proxy_error(client, status, kind, &message);
}

fn validate_post_request_line(
    client: &mut UnixStream,
    request_line: &str,
    expected_path: &str,
) -> bool {
    let parts: Vec<&str> = request_line.split(' ').collect();
    let [method, request_target, version] = parts.as_slice() else {
        send_status_body(client, "400 Bad Request", "malformed HTTP request line");
        return false;
    };
    if *version != "HTTP/1.1" {
        if version.starts_with("HTTP/") {
            send_status_body(
                client,
                "505 HTTP Version Not Supported",
                "host proxy requires HTTP/1.1; HTTP/1.0 is not supported",
            );
        } else {
            send_status_body(client, "400 Bad Request", "invalid HTTP version");
        }
        return false;
    }
    if !is_valid_method(method) {
        send_status_body(client, "400 Bad Request", "invalid HTTP method token");
        return false;
    }
    if *method != "POST" || *request_target != expected_path {
        send_status_body(
            client,
            "403 Forbidden",
            &format!("host proxy only permits POST {expected_path}"),
        );
        return false;
    }
    true
}

fn handle_client(
    mut client: UnixStream,
    upstream: &AgentUpstream,
    judge_invocation_id: u64,
    shutdown: &AtomicBool,
) {
    let judge_cancel = match &upstream.role {
        UpstreamRole::Judge(js) => Some((js.as_ref(), judge_invocation_id)),
        UpstreamRole::Agent(_) => None,
    };
    if judge_cancel.is_some_and(|(js, id)| !js.is_invocation_active(id)) {
        return;
    }
    let target = recover_poison(upstream.target.read()).clone();
    let generation = match &upstream.role {
        UpstreamRole::Agent(ledger) => ledger.current_generation(),
        UpstreamRole::Judge(_) => 0,
    };
    let (head, leftover) = match read_request_head_with_timeout(
        &mut client,
        HEADER_READ_TIMEOUT,
        shutdown,
        judge_cancel,
    ) {
        HeadRead::Closed => return,
        HeadRead::TooLarge => {
            return send_status_body(
                &mut client,
                "431 Request Header Fields Too Large",
                "request headers exceed 16 KiB limit",
            );
        }
        HeadRead::BadRequest => {
            return send_status_body(
                &mut client,
                "400 Bad Request",
                "malformed HTTP request head",
            );
        }
        HeadRead::Timeout => {
            return send_proxy_error(
                &mut client,
                "408 Request Timeout",
                "retry",
                "request header read timed out",
            );
        }
        HeadRead::Head { head, leftover } => (head, leftover),
    };
    let Ok(head_text) = std::str::from_utf8(&head) else {
        return send_status_body(
            &mut client,
            "400 Bad Request",
            "request headers are not valid UTF-8",
        );
    };
    let mut lines = head_text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    if !validate_post_request_line(&mut client, request_line, target.expected_path) {
        return;
    }
    let headers: Vec<&str> = lines.collect();
    let Ok(ForwardHeaders {
        headers: forwarded_headers,
        framing,
    }) = parse_forward_headers(&headers)
    else {
        return send_status_body(
            &mut client,
            "400 Bad Request",
            "malformed HTTP request headers",
        );
    };
    let raw_body = match read_request_body(
        &mut client,
        &leftover,
        framing,
        upstream.timeout,
        shutdown,
        judge_cancel,
    ) {
        Ok(body) => body,
        Err(BodyReadError::BadRequest) => {
            if !shutdown.load(Ordering::Relaxed)
                && judge_cancel.is_none_or(|(js, id)| js.is_invocation_active(id))
            {
                send_status_body(
                    &mut client,
                    "400 Bad Request",
                    "malformed HTTP request body",
                );
            }
            return;
        }
        Err(BodyReadError::TooLarge) => {
            return send_status_body(
                &mut client,
                "413 Payload Too Large",
                "request body exceeds 64 MiB limit",
            );
        }
        Err(BodyReadError::TrailerTooLarge) => {
            return send_status_body(
                &mut client,
                "431 Request Header Fields Too Large",
                "request chunked trailers exceed 16 KiB limit",
            );
        }
        Err(BodyReadError::Timeout) => {
            return send_proxy_error(
                &mut client,
                "408 Request Timeout",
                "retry",
                "request body read timed out",
            );
        }
    };
    let (body, _in_flight) = match &upstream.role {
        UpstreamRole::Judge(js) => {
            if !judge_request_live(&mut client, js, judge_invocation_id, shutdown) {
                return;
            }
            let body = match validate_and_normalize_judge_request_body(
                target.provider,
                js.shared.expected_model(),
                js.shared.label(),
                raw_body,
            ) {
                Ok(normalized) => normalized,
                Err(reason) => {
                    return send_json_status_body(&mut client, "400 Bad Request", &reason);
                }
            };
            let in_flight =
                match js.acquire_in_flight(judge_invocation_id, upstream.timeout, shutdown) {
                    Ok(guard) => guard,
                    Err(InFlightAcquireError::Shutdown | InFlightAcquireError::InvocationEnded) => {
                        return;
                    }
                    Err(InFlightAcquireError::Timeout) => {
                        return send_proxy_error(
                            &mut client,
                            "408 Request Timeout",
                            "retry",
                            &format!(
                                "timed out waiting for active {} slot request",
                                js.shared.label()
                            ),
                        );
                    }
                };
            if !judge_request_live(&mut client, js, judge_invocation_id, shutdown) {
                return;
            }
            if js.shared.ensure_persisted().is_err() {
                return send_proxy_error(
                    &mut client,
                    "500 Internal Server Error",
                    "fatal",
                    &format!(
                        "host proxy could not persist authoritative {} usage ledger",
                        js.shared.label()
                    ),
                );
            }
            if js.shared.is_budget_exceeded() {
                let msg = if js.shared.label() == "referee" {
                    "run budget_dollars exceeded"
                } else {
                    "judge_budget_dollars exceeded"
                };
                return send_proxy_error(&mut client, "429 Too Many Requests", "fatal", msg);
            }
            (body, Some(in_flight))
        }
        UpstreamRole::Agent(ledger) => {
            let body = match normalize_agent_request_body(
                target.provider,
                ledger.authoritative_builtin(),
                raw_body,
            ) {
                Ok(normalized) => normalized,
                Err(reason) => return send_status_body(&mut client, "400 Bad Request", reason),
            };
            if ledger.ensure_persisted().is_err() {
                return send_proxy_error(
                    &mut client,
                    "500 Internal Server Error",
                    "fatal",
                    "host proxy could not persist authoritative usage ledger",
                );
            }
            (body, None)
        }
    };
    let _ = client.set_read_timeout(None);
    let token =
        match resolve_token_for_proxy(&upstream.http, target.provider, &target.auth_file, None) {
            Ok(token) => token,
            Err(error) => return send_auth_error(&mut client, error),
        };
    if let UpstreamRole::Judge(js) = &upstream.role
        && !judge_request_live(&mut client, js, judge_invocation_id, shutdown)
    {
        return;
    }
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
    let meter_target = match &upstream.role {
        UpstreamRole::Agent(ledger) => StreamMeterTarget::Agent { ledger, generation },
        UpstreamRole::Judge(js) => StreamMeterTarget::Judge {
            slot: js,
            invocation_id: judge_invocation_id,
            req_id: js.begin_upstream_request(judge_invocation_id, body.len() as u64),
        },
    };
    let response = match request.send(&body[..]) {
        Ok(response) => response,
        Err(error) => {
            if let StreamMeterTarget::Judge {
                slot,
                invocation_id,
                req_id,
            } = meter_target
            {
                slot.abort_upstream_request(invocation_id, req_id);
            }
            let classified = classify_transport_error(
                &format!("the request to {} failed", target.upstream_url),
                error,
            );
            return send_auth_error(&mut client, classified);
        }
    };
    stream_upstream_response(
        &mut client,
        response,
        target.provider,
        meter_target,
        shutdown,
    );
}

#[cfg(test)]
mod tests {
    use super::judge_guard::BodyFraming;
    use super::*;

    #[test]
    fn read_head_and_body_handle_max_duration_timeout_without_overflow() {
        let Ok((mut client, mut server)) = UnixStream::pair() else {
            panic!("unix stream pair");
        };
        let payload = b"POST /responses HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello";
        if let Err(err) = client.write_all(payload) {
            panic!("write request: {err}");
        }
        if let Err(err) = client.shutdown(Shutdown::Write) {
            panic!("shutdown write: {err}");
        }
        let huge = Duration::from_secs(u64::MAX);
        let shutdown = AtomicBool::new(false);
        let (head, leftover) =
            match read_request_head_with_timeout(&mut server, huge, &shutdown, None) {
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
            None,
        );
        assert!(matches!(body, Ok(ref bytes) if bytes == b"hello"));
    }
}
