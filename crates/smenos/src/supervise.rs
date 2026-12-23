use crate::auth::{login_command_hint, resolve_account_auth_file, validate_account_name};
use crate::config::{
    AGENT_VARIABLE, AGENTS_DIRECTORY_NAME, BIN_DIRECTORY_NAME, CATALOG_DIRECTORY_NAME,
    CATALOG_FILE_NAME, CONFIG_FILE_NAME, CONTROL_SOCKET_FILE_NAME, Config, Direction,
    FRONTIER_DIRECTORY_NAME, FRONTIER_FILE_NAME, JOURNAL_FILE_NAME, JUDGE_DIRECTORY_NAME,
    NativeRunner, Objective, PACKAGE_VARIABLE, Package, Prices, Provider, RECORD_DIRECTORY_NAME,
    RECORD_FILE_NAME, RESULTS_COMMAND, RETRACT_COMMAND, RUN_VARIABLE, RoleSlot, SUBMIT_COMMAND,
    SUBMIT_DIRECTORY_NAME, SandboxMode, clean_absolute_path, directory_create, file_read,
    files_copy, files_regular, prices_check, resolve_cli_path, scrub_proxy_env, text_read,
    validate_role_name,
};
use crate::fs_safe::{
    CleanupMode, chmod_dir_nofollow, ensure_owner_rwx_io, is_atomic_write_temp_name,
    is_untrusted_cleanup_name, next_untrusted_cleanup_path, open_append_regular_in_dir_nofollow,
    open_dir_nofollow, open_regular_nofollow, proc_fd_child_path, read_dir_at,
    read_regular_at_capped, read_regular_nofollow, remove_dir_all_safe, remove_untrusted_dir,
    write_atomic_in_dir_nofollow,
};
use crate::judge::{
    CommitDelta, JudgeRuntime, Judging, JudgingOutcome, Judgment, Outcome, POLL_PAUSE,
    PreflightOutcome, Preflighting, RecheckScratch, Rechecking, WithdrawnDelta,
    combine_recheck_spend, duplicate_finding, group_kill, withdraws_wrong,
};
use crate::proxy::{PROXY_SOCKET_INSIDE, Proxy};
use crate::referee::{
    self, ModelEndpoint, RefereeDecision, RefereeError, RefereeVerdict, StretchOutcome,
};
use crate::results::{
    self, FailureReason, Judged, Score, Verdict, author_directory, files_directory,
};
use crate::sandbox::{
    Bind, Bwrap, Confinement, MemoryLimit, OomPolicy, PACKAGE_INSIDE, SANDBOX_TMP,
    package_binds_for_agent,
};
use crate::snapshot::{self, PartAssets, SnapshotMode};
use crate::spend::{
    AgentEpoch, AgentJournal, AgentSpendState, TokenCounts, add_finite_dollars, agent_spend_state,
    referee_spend_total,
};
use crate::spool::{self, Accepted, SpoolReply, SpooledKind, StageError};
use crate::status;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::net::Shutdown;
use std::num::NonZeroUsize;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const WORK_DIRECTORY_NAME: &str = "work";
pub const AGENT_JOURNAL_FILE_NAME: &str = "journal.jsonl";
pub const EXIT_CONTINUE: &str = "continue";
pub const EXIT_FINISHED: &str = "finished";
pub const EXIT_RESTART: &str = "restart";
pub const EXIT_ENDED: &str = "ended";
pub const EXIT_REJECTED: &str = "rejected";
pub const EXIT_USAGE_LIMIT: &str = "usage_limit";
pub const EXIT_JUDGE_USAGE_LIMIT: &str = "judge_usage_limit";
pub const EVENT_START: &str = "start";
pub const EVENT_END: &str = "end";
pub const EVENT_RUN_EXTENDED: &str = "run_extended";
pub const EVENT_AGENT_START: &str = "agent_start";
pub const EVENT_AGENT_FINISHED: &str = "agent_finished";
pub const EVENT_AGENT_QUIESCED: &str = "agent_quiesced";
const EVENT_END_WARNING: &str = "end_warning";
pub const EVENT_SUBMISSION: &str = "submission";
pub const EVENT_RESULT: &str = "result";
pub const EVENT_RETRACTED: &str = "retracted";
const EVENT_RECHECK: &str = "recheck";
pub const EVENT_RECORD: &str = "record";
pub const EVENT_RECORD_NONE: &str = "record_none";
pub const EVENT_FRONTIER: &str = "frontier";
pub const EVENT_CATALOG: &str = "catalog";
pub const EVENT_AGENT_REPLACED: &str = "agent_replaced";
pub const EVENT_AGENT_MODIFIED: &str = "agent_modified";
pub const EVENT_LEG_RESET: &str = "leg_reset";
pub const EVENT_LEG_CAP_WARNING: &str = "leg_cap_warning";
pub const EVENT_REFEREE_CHECK: &str = "referee_check";
pub const EVENT_STRETCH_TARGET: &str = "stretch_target";
const INBOX_PART_KIND: &str = "continues";
const INBOX_MODIFY_KIND: &str = "modified";
const INBOX_CONTINUE_IMMEDIATE: &str = "Continue.\n";
const INBOX_CONTINUES: &str = "The run continues.\n";
const INBOX_CONTINUES_BACKOFF: &str = "The run continues. Do not end your turn just to wait, poll, or reset context (ending a turn does not reset $SMENOS_SESSION/transcript.json); pick concrete work consistent with your role and work in work/.\n";
const INBOX_CONTINUES_TASK_CHANGED: &str = "The run continues. Your task instructions in $SMENOS_SESSION/task.md changed; read $SMENOS_SESSION/task.md before your next step.\n";
const INBOX_MODIFIED_TASK_CHANGED: &str = "Your task instructions in $SMENOS_SESSION/task.md changed; read $SMENOS_SESSION/task.md before your next step.\n";
static AGENT_UNIT_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_agent_unit_name() -> String {
    let seq = AGENT_UNIT_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("smenos-agent-{}-{seq}.scope", std::process::id())
}
const CONTINUE_RAPID_FACTOR: u64 = 4;
const CONTINUE_BACKOFF_MAX_SHIFT: u32 = 5;
const INBOX_DIRECTORY_NAME: &str = "inbox";
const HOME_DIRECTORY_NAME: &str = "home";
const TMP_DIRECTORY_NAME: &str = "tmp";
const OUTPUT_FILE_NAME: &str = "output";
const TRACES_DIRECTORY_NAME: &str = "traces";
const PROMPT_FILE_NAME: &str = "prompt.md";
const TASK_FILE_NAME: &str = "task.md";
const TRANSCRIPT_FILE_NAME: &str = "transcript.json";
const BATON_STAGING_NAME: &str = "baton.tmp";
const STARTING_RECORD_NUMBER: u64 = 0;
const AGENT_REPLIED_STATUS: i32 = 0;
const AGENT_FAILED_STATUS: i32 = 1;
const AGENT_USAGE_LIMIT_STATUS: i32 = 3;
const SECONDS_PER_MINUTE: u64 = 60;
const BYTES_PER_MIB: u64 = 1024 * 1024;
const CONTROL_SOCKET_MODE: u32 = 0o600;
const CONTROL_SERVER_IO_TIMEOUT: Duration = Duration::from_millis(500);
const CONTROL_CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_ACCEPT_MAX_PER_TICK: usize = 32;
const CONTROL_REQUEST_BYTES_MAX: usize = 65536;
const CONTROL_RESPONSE_BYTES_MAX: usize = 16384;
const LIVE_BRIEF_BYTES_MAX: u64 = 1024 * 1024;
const LIVE_TASK_READ_BYTES_MAX: u64 = 4 * 1024 * 1024;
const LIVE_FIELD_BYTES_MAX: usize = 256;
const UNIX_SUN_PATH_LIMIT: usize = 107;
const SESSION_LEG_FILE_PREFIX: &str = ".leg-";
const SESSION_WARNED_FILE_PREFIX: &str = ".warned-";
const SESSION_LATCHED_FILE_PREFIX: &str = ".latched-";
const UNSEEDED_SESSION_LEG: u64 = 0;
const DEFAULT_AGENT_PROMPT: &str = include_str!("../../agent/prompt.md");
const EXTEND_USAGE: &str = "smenos extend <run> [--add-minutes <minutes>] [--budget-dollars <dollars>] [--judge-concurrency <n>]";
const REPLACE_USAGE: &str = "smenos replace <run> <agent> [--brief <file> | --no-brief] [--role <name>] [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] [--account <name>] [--message <text>]";
const MODIFY_USAGE: &str = "smenos modify <run> <agent> [--brief <file> | --no-brief] [--role <name>] [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] [--message <text>] [--restart]";
const DRAIN_USAGE: &str = "smenos drain <run> [--max-submissions <n>]";
const STOP_USAGE: &str = "smenos stop <run>";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Part {
    First,
    Next,
    Drain {
        max_submissions: Option<NonZeroUsize>,
    },
}

struct Prior {
    ended: bool,
    start_count: u64,
    agents: u32,
    effective_roles: Option<Vec<String>>,
    events: Vec<status::Event>,
    last_event_at: Option<u64>,
    starts: Vec<u64>,
    current_legs: Vec<u64>,
    leg_trace_offsets: Vec<u64>,
    leg_submissions: Vec<u64>,
    pool_consecutive_stalls: u32,
    baton_advance_epoch: u64,
    leg_seed_baton_epochs: Vec<u64>,
    consecutive_stalls: Vec<u32>,
    leg_advanced_batons: Vec<bool>,
    leg_cap_warnings: Vec<Option<(String, u64)>>,
    referee_spent: f64,
    submissions: u64,
    unjudged: VecDeque<Accepted>,
    record: Option<u64>,
    frontier: Vec<u64>,
    catalog: Vec<u64>,
    results: Vec<Judged>,
}

#[derive(PartialEq, Eq)]
enum Standing {
    SingleDirection(Option<u64>),
    ParetoFrontier(Vec<u64>),
    Catalog(Vec<u64>),
}

enum Reason {
    Time,
    Budget,
    UsageLimit {
        agent: u32,
        output_last_line: Option<String>,
    },
    JudgeUsageLimit {
        submission: u64,
        output_last_line: Option<String>,
    },
    Interrupted,
    AgentsEnded,
    AgentsFinished,
    Drained,
    DrainLimit,
}

impl Reason {
    fn name(&self) -> &'static str {
        match self {
            Reason::Time => "time",
            Reason::Budget => "budget",
            Reason::UsageLimit { .. } => EXIT_USAGE_LIMIT,
            Reason::JudgeUsageLimit { .. } => EXIT_JUDGE_USAGE_LIMIT,
            Reason::Interrupted => "interrupted",
            Reason::AgentsEnded => "agents_ended",
            Reason::AgentsFinished => "agents_finished",
            Reason::Drained => "drained",
            Reason::DrainLimit => "drain_limit",
        }
    }
}

#[derive(Clone, Copy)]
enum RefereeTrigger {
    ContextGrowth,
    Interval,
    ExitZero,
}

impl RefereeTrigger {
    fn as_str(self) -> &'static str {
        match self {
            RefereeTrigger::ContextGrowth => "context_growth",
            RefereeTrigger::Interval => "interval",
            RefereeTrigger::ExitZero => "exit_0",
        }
    }
}

struct InFlightReferee {
    leg: u64,
    trigger: RefereeTrigger,
    ctx_at_trigger: u64,
    tool_calls_at_trigger: u64,
    handle: JoinHandle<Result<RefereeVerdict, RefereeError>>,
}

#[derive(Clone, Default)]
struct LegTaskHints {
    seeded_line: Option<String>,
    stretch_line: Option<String>,
}

#[derive(Clone)]
enum LegResetReason {
    LegBudget,
    ContextWindow,
    IdleTurn,
    Referee {
        plateau_score: u8,
        diagnosis: String,
    },
}

impl LegResetReason {
    fn as_str(&self) -> &'static str {
        match self {
            LegResetReason::LegBudget => "leg_budget",
            LegResetReason::ContextWindow => "context_window",
            LegResetReason::IdleTurn => "idle_turn",
            LegResetReason::Referee { .. } => "referee",
        }
    }
}

enum Life {
    PreparingLeg {
        leg: u64,
        direction: Direction,
        handle: JoinHandle<Result<StretchOutcome, RefereeError>>,
    },
    Running(Running),
    WaitingRefereeContinue {
        after: Option<Instant>,
    },
    WaitingContinue {
        after: Instant,
    },
    WaitingRestart {
        after: Instant,
    },
    Ended,
    Finished,
    UsageLimited,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CredentialIdentity {
    provider: Provider,
    auth_file: PathBuf,
}

fn resolve_auth_file_identity(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(_) => path.to_path_buf(),
    }
}

fn agent_credential(config: &Config, agent: u32) -> CredentialIdentity {
    let native = config.runner_for_agent(agent);
    CredentialIdentity {
        provider: native.provider,
        auth_file: resolve_auth_file_identity(native.auth_file),
    }
}

fn shares_credential(
    left: Option<&CredentialIdentity>,
    right: Option<&CredentialIdentity>,
) -> bool {
    matches!((left, right), (Some(left), Some(right)) if left == right)
}

struct Running {
    child: Child,
    unit: Option<String>,
    output: File,
    output_start: u64,
    started_at: Instant,
    start_tool_calls: u64,
}

impl Running {
    fn output_last_line(&mut self) -> std::io::Result<Option<String>> {
        self.output.seek(SeekFrom::Start(self.output_start))?;
        let mut bytes = Vec::new();
        self.output.read_to_end(&mut bytes)?;
        Ok(bytes
            .split(|byte| *byte == b'\n')
            .rfind(|line| !line.trim_ascii().is_empty())
            .map(|line| String::from_utf8_lossy(line).into_owned()))
    }
}

struct LatchedHardCap {
    reason: LegResetReason,
    tokens_at_cap: TokenCounts,
    tool_calls_at_cap: u64,
    deadline: Instant,
    tracked_staging: BTreeMap<String, spool::StagingDirState>,
}

struct Agent {
    number: u32,
    current_leg: u64,
    leg_submissions: u64,
    consecutive_stalls: u32,
    leg_advanced_baton: bool,
    leg_seed_baton_epoch: u64,
    leg_resumed: bool,
    leg_cap_warned: bool,
    latched_hard_cap: Option<LatchedHardCap>,
    leg_trace_start_offset: u64,
    leg_start_at: u64,
    last_referee_ctx: u64,
    last_referee_tool_calls: u64,
    last_referee_at: Instant,
    in_flight_referee: Option<InFlightReferee>,
    task_hints: LegTaskHints,
    credential: Option<CredentialIdentity>,
    session: PathBuf,
    has_session: bool,
    starts: u64,
    restart_times: VecDeque<Instant>,
    continue_streak: u32,
    unhealthy_streak: u32,
    life: Life,
    journal: AgentJournal,
    spend_state: AgentSpendState,
}

impl Agent {
    fn is_active(&self) -> bool {
        matches!(
            self.life,
            Life::PreparingLeg { .. }
                | Life::Running(_)
                | Life::WaitingRefereeContinue { .. }
                | Life::WaitingContinue { .. }
                | Life::WaitingRestart { .. }
        )
    }
}

struct Journal {
    file: File,
}

#[derive(Clone, Default)]
struct SlotOverride {
    model: Option<String>,
    reasoning_effort: Option<String>,
    prices: Option<Prices>,
    auth_file: Option<PathBuf>,
}

enum AgentLaunch {
    BuiltIn,
    Custom(PathBuf),
}

struct Setup {
    run: PathBuf,
    config: Config,
    package: Package,
    prompt: Option<String>,
    operating_principle: Option<String>,
    slot_roles: Option<Vec<RoleSlot>>,
    slot_overrides: Vec<SlotOverride>,
    auth_dirs: Vec<PathBuf>,
    bwrap: Option<Bwrap>,
    proxy: Option<Proxy>,
    memory: Option<MemoryLimit>,
    judge_memory: MemoryLimit,
    preflight_memory: Option<MemoryLimit>,
    recheck_memory: Option<MemoryLimit>,
    executable: PathBuf,
    launch: Option<AgentLaunch>,
}

impl Setup {
    fn launch_program(&self) -> Option<&Path> {
        match &self.launch {
            Some(AgentLaunch::BuiltIn) => Some(&self.executable),
            Some(AgentLaunch::Custom(program)) => Some(program),
            None => None,
        }
    }

    fn effective_role(&self, agent: u32) -> Option<(&str, Option<&str>)> {
        self.slot_roles.as_ref().map(|roles| {
            let slot = &roles[agent as usize - 1];
            (slot.name.as_str(), slot.brief.as_deref())
        })
    }

    fn effective_runner(&self, agent: u32) -> NativeRunner<'_> {
        let slot = &self.slot_overrides[agent as usize - 1];
        let mut native = self.config.runner_for_agent(agent);
        if let Some(model) = slot.model.as_deref() {
            native.model = model;
        }
        if let Some(effort) = slot.reasoning_effort.as_deref() {
            native.reasoning_effort = effort;
        }
        if let Some(auth_file) = slot.auth_file.as_deref() {
            native.auth_file = auth_file;
        }
        native
    }

    fn effective_model(&self, agent: u32) -> &str {
        self.effective_runner(agent).model
    }

    fn effective_reasoning_effort(&self, agent: u32) -> &str {
        self.effective_runner(agent).reasoning_effort
    }

    fn effective_prices(&self, agent: u32) -> &Prices {
        self.slot_overrides[agent as usize - 1]
            .prices
            .as_ref()
            .unwrap_or_else(|| self.config.prices_for_agent(agent))
    }

    fn judge_runtime(&self) -> JudgeRuntime<'_> {
        JudgeRuntime {
            bwrap: self.bwrap.as_ref(),
            judge_proxy_sockets: self
                .proxy
                .as_ref()
                .map(Proxy::judge_sockets)
                .filter(|sockets| !sockets.is_empty()),
            judge_memory: &self.judge_memory,
            preflight_memory: self.preflight_memory.as_ref(),
            recheck_memory: self.recheck_memory.as_ref(),
        }
    }
}

enum BriefUpdate {
    Set(PathBuf),
    Clear,
}

impl BriefUpdate {
    fn from_wire(brief: Option<PathBuf>, no_brief: bool) -> Result<Option<Self>, String> {
        match (brief, no_brief) {
            (Some(_), true) => Err(
                "cannot combine --brief and --no-brief; pass --brief <file> to set a role brief or --no-brief to clear it"
                    .to_owned(),
            ),
            (Some(path), false) => Ok(Some(Self::Set(path))),
            (None, true) => Ok(Some(Self::Clear)),
            (None, false) => Ok(None),
        }
    }

    fn into_wire(update: Option<Self>) -> (Option<PathBuf>, bool) {
        match update {
            Some(Self::Set(path)) => (Some(path), false),
            Some(Self::Clear) => (None, true),
            None => (None, false),
        }
    }
}

enum ResolvedBriefUpdate {
    Set(String),
    Clear,
}

struct LiveAgentUpdate {
    agent: u32,
    role: Option<String>,
    brief: Option<BriefUpdate>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    prices: Option<Prices>,
    account: Option<String>,
    auth_file: Option<PathBuf>,
    message: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
enum ControlRequest {
    Stop,
    Extend {
        #[serde(default)]
        add_minutes: Option<f64>,
        #[serde(default)]
        budget_dollars: Option<f64>,
        #[serde(default)]
        judge_concurrency: Option<u32>,
    },
    Replace {
        agent: u32,
        #[serde(default)]
        role: Option<String>,
        #[serde(default)]
        brief: Option<PathBuf>,
        #[serde(default)]
        no_brief: bool,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        reasoning_effort: Option<String>,
        #[serde(default)]
        prices: Option<Prices>,
        #[serde(default)]
        account: Option<String>,
        #[serde(default)]
        auth_file: Option<PathBuf>,
        #[serde(default)]
        message: Option<String>,
    },
    Modify {
        agent: u32,
        #[serde(default)]
        role: Option<String>,
        #[serde(default)]
        brief: Option<PathBuf>,
        #[serde(default)]
        no_brief: bool,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        reasoning_effort: Option<String>,
        #[serde(default)]
        prices: Option<Prices>,
        #[serde(default)]
        message: Option<String>,
        #[serde(default)]
        restart: bool,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum ControlReply {
    Stopped,
    Ok {
        ends_at: u64,
        remaining_minutes: f64,
        part_minutes: f64,
        budget_dollars: f64,
        judge_concurrency: u32,
    },
    AgentReplaced {
        agent: u32,
        role: Option<String>,
        model: String,
        prices: Prices,
    },
    AgentModified {
        agent: u32,
        role: Option<String>,
        model: String,
        prices: Prices,
        task_changed: bool,
        restarted: bool,
    },
    Error {
        error: String,
    },
}

struct ControlSocket {
    listener: UnixListener,
    path: PathBuf,
}

impl ControlSocket {
    fn bind(run: &Path, run_dir: &File) -> Result<Self, String> {
        let path = run.join(CONTROL_SOCKET_FILE_NAME);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "{} is a symlink; remove it before starting the run",
                    path.display()
                ));
            }
            Ok(metadata) if metadata.file_type().is_socket() => match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "cannot remove stale control socket {}: {error}",
                        path.display()
                    ));
                }
            },
            Ok(_) => {
                return Err(format!(
                    "{} exists and is not a Unix socket; remove it before starting the run",
                    path.display()
                ));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("cannot inspect {}: {error}", path.display()));
            }
        }
        let bind_path = control_socket_access_path(run_dir, &path);
        let listener = UnixListener::bind(&bind_path).map_err(|error| {
            if error.kind() == ErrorKind::InvalidInput {
                format!(
                    "cannot bind control socket {}: {error}; move the run directory to a shorter path",
                    path.display()
                )
            } else {
                format!("cannot bind control socket {}: {error}", path.display())
            }
        })?;
        let guard = Self { listener, path };
        std::fs::set_permissions(
            &guard.path,
            std::fs::Permissions::from_mode(CONTROL_SOCKET_MODE),
        )
        .map_err(|error| {
            format!(
                "cannot set permissions on control socket {}: {error}",
                guard.path.display()
            )
        })?;
        guard.listener.set_nonblocking(true).map_err(|error| {
            format!(
                "cannot set non-blocking mode on control socket {}: {error}",
                guard.path.display()
            )
        })?;
        Ok(guard)
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn control_socket_access_path(run_dir: &File, full_path: &Path) -> PathBuf {
    if full_path.as_os_str().as_encoded_bytes().len() < UNIX_SUN_PATH_LIMIT {
        full_path.to_path_buf()
    } else {
        proc_fd_child_path(run_dir, CONTROL_SOCKET_FILE_NAME)
    }
}

fn control_read_line_capped(
    stream: &mut UnixStream,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + timeout;
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 512];
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err("control message timed out".to_owned());
        };
        if remaining.is_zero() {
            return Err("control message timed out".to_owned());
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut chunk) {
            Ok(0) => {
                if buffer.is_empty() {
                    return Err("empty control message".to_owned());
                }
                return Ok(buffer);
            }
            Ok(count) => {
                let slice = &chunk[..count];
                if let Some(newline) = slice.iter().position(|byte| *byte == b'\n') {
                    if buffer.len() + newline > limit {
                        return Err(format!("control message exceeds {limit} bytes"));
                    }
                    buffer.extend_from_slice(&slice[..newline]);
                    return Ok(buffer);
                }
                if buffer.len() + count > limit {
                    return Err(format!("control message exceeds {limit} bytes"));
                }
                buffer.extend_from_slice(slice);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == ErrorKind::WouldBlock || error.kind() == ErrorKind::TimedOut =>
            {
                return Err("control message timed out".to_owned());
            }
            Err(error) => return Err(format!("cannot read control message: {error}")),
        }
    }
}

fn control_write_reply(stream: &mut UnixStream, reply: &ControlReply) {
    let Ok(mut line) = serde_json::to_string(reply) else {
        unreachable!("control reply serializes");
    };
    line.push('\n');
    let _ = stream.set_write_timeout(Some(CONTROL_SERVER_IO_TIMEOUT));
    let _ = stream.write_all(line.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

fn validate_add_minutes(minutes: f64) -> Result<Duration, String> {
    if !minutes.is_finite() || minutes <= 0.0 {
        return Err(format!(
            "add_minutes is {minutes}; give a finite number of minutes above zero"
        ));
    }
    let duration =
        Duration::try_from_secs_f64(minutes * SECONDS_PER_MINUTE as f64).map_err(|_| {
            format!("add_minutes is {minutes}, which is too large to time; give fewer minutes")
        })?;
    if duration.is_zero() {
        return Err(format!(
            "add_minutes is {minutes}, which is too small to time; give a larger number of minutes"
        ));
    }
    Ok(duration)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Running,
    DrainingJudges,
    Ending,
}

enum DispatchBudget<'a> {
    Unlimited,
    Capped(&'a mut usize),
    Paused,
}

enum RetractFailure {
    InvalidNumber,
    CannotReplaceSelf,
    AlreadyPreflighting,
    AlreadyJudging,
    AlreadyRetracted,
    AlreadySettled { verdict: String },
    NotFound,
}

impl RetractFailure {
    fn detail(&self) -> String {
        match self {
            RetractFailure::InvalidNumber => "submission numbers start at 1".to_owned(),
            RetractFailure::CannotReplaceSelf => "a submission cannot replace itself".to_owned(),
            RetractFailure::AlreadyPreflighting => "it is already running preflight".to_owned(),
            RetractFailure::AlreadyJudging => "it is already judging".to_owned(),
            RetractFailure::AlreadyRetracted => "it was already retracted".to_owned(),
            RetractFailure::AlreadySettled { verdict } => {
                format!("it is already settled ({verdict})")
            }
            RetractFailure::NotFound => "it was not found".to_owned(),
        }
    }
}

enum RetractOutcome {
    Retracted {
        leg_number: u64,
    },
    Rejected {
        leg_number: u64,
        reason: RetractFailure,
    },
}

struct InFlightPreflight {
    accepted: Accepted,
    preflighting: Preflighting,
}

struct InFlightJudging {
    accepted: Accepted,
    judging: Judging,
    snapshot_version: u64,
}

enum ReadyVerdict {
    Recheckable {
        files: Vec<String>,
        judgment: Judgment,
        scratch: RecheckScratch,
        snapshot_version: u64,
    },
    Final {
        files: Vec<String>,
        judgment: Judgment,
    },
}

struct ReadySubmission {
    number: u64,
    agent: u32,
    leg: u64,
    leg_number: u64,
    verdict: ReadyVerdict,
}

struct ActiveRecheck {
    number: u64,
    agent: u32,
    leg: u64,
    leg_number: u64,
    files: Vec<String>,
    current_version: u64,
    command_spend_dollars: Option<f64>,
    rechecking: Rechecking,
}

struct CommittedWithdrawal {
    commit_version: u64,
    number: u64,
    withdrawn_by: u64,
}

fn select_usage_limit(
    current: &mut Option<(u64, Option<String>)>,
    number: u64,
    output_last_line: Option<String>,
) {
    if current.as_ref().is_none_or(|(held, _)| number < *held) {
        *current = Some((number, output_last_line));
    }
}

struct Supervisor {
    setup: Setup,
    journal: Journal,
    agents: Vec<Agent>,
    results: Vec<Judged>,
    standing: Standing,
    submissions: u64,
    preflight_pending: VecDeque<Accepted>,
    preflighting: Vec<InFlightPreflight>,
    pending: BTreeMap<u64, Accepted>,
    judging: Vec<InFlightJudging>,
    ready: BTreeMap<u64, ReadySubmission>,
    rechecking: Option<ActiveRecheck>,
    commit_version: u64,
    result_commit_versions: BTreeMap<u64, u64>,
    withdrawal_commit_versions: Vec<CommittedWithdrawal>,
    usage_limited: Vec<(u64, u32, u64, u64)>,
    referee_spent: f64,
    pool_consecutive_stalls: u32,
    baton_advance_epoch: u64,
    budget_dollars: f64,
    judge_concurrency: u32,
    part_start_at: u64,
    deadline: Instant,
    ends_at: Duration,
    end_warned: bool,
    phase: Phase,
    interrupted: Arc<AtomicBool>,
    control: Option<ControlSocket>,
    _lock: File,
}

fn settled(
    results: &[Judged],
    number: u64,
    author: Option<(u32, u64)>,
    isolated: bool,
    judgment: Judgment,
) -> Judgment {
    assert!(
        judgment.withdraws.is_empty()
            || matches!(
                judgment.verdict,
                Verdict::Valid { .. }
                    | Verdict::Invalid {
                        failure_reason: FailureReason::Scientific,
                        ..
                    }
            ),
        "only valid or scientific-invalid judgments may carry withdrawals"
    );
    let spend_dollars = judgment.spend_dollars;
    if let Err(why) = results::withdrawable(results, number, &judgment.withdraws) {
        return withdraws_wrong(&why, spend_dollars);
    }
    if let Verdict::Valid {
        score: Score::Finding { dedup_key, .. },
        ..
    } = &judgment.verdict
    {
        let existing = if isolated {
            results::duplicate_dedup_key(
                results.iter().filter(|result| {
                    result.agent.is_none()
                        || author.is_some_and(|(agent, leg)| {
                            result.agent == Some(agent) && result.leg == Some(leg)
                        })
                }),
                dedup_key,
                &judgment.withdraws,
            )
        } else {
            results::duplicate_dedup_key(results.iter(), dedup_key, &judgment.withdraws)
        };
        if let Some(existing) = existing {
            return duplicate_finding(dedup_key, existing, spend_dollars);
        }
    }
    judgment
}

fn since_epoch() -> Duration {
    let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        unreachable!("the clock is after 1970");
    };
    since
}

impl Journal {
    fn event(&mut self, event: Value) -> Result<(), String> {
        self.event_at(event, since_epoch().as_secs())
    }

    fn event_at(&mut self, mut event: Value, at: u64) -> Result<(), String> {
        event["at"] = json!(at);
        self.file
            .write_all(format!("{event}\n").as_bytes())
            .map_err(|error| format!("cannot write {JOURNAL_FILE_NAME}: {error}"))
    }
}

fn trace_open(path: &Path) -> std::io::Result<File> {
    let mut trace = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    if trace.metadata()?.len() > 0 {
        let mut last = [0];
        trace.seek(SeekFrom::End(-1))?;
        trace.read_exact(&mut last)?;
        if last != *b"\n" {
            trace.write_all(b"\n")?;
        }
    }
    Ok(trace)
}

fn session_directory(run: &Path, agent: u32) -> PathBuf {
    run.join(AGENTS_DIRECTORY_NAME).join(agent.to_string())
}

fn session_leg_path(run: &Path, agent: u32) -> PathBuf {
    run.join(AGENTS_DIRECTORY_NAME)
        .join(format!("{SESSION_LEG_FILE_PREFIX}{agent}"))
}

fn session_warned_path(run: &Path, agent: u32) -> PathBuf {
    run.join(AGENTS_DIRECTORY_NAME)
        .join(format!("{SESSION_WARNED_FILE_PREFIX}{agent}"))
}

fn session_latched_path(run: &Path, agent: u32) -> PathBuf {
    run.join(AGENTS_DIRECTORY_NAME)
        .join(format!("{SESSION_LATCHED_FILE_PREFIX}{agent}"))
}

fn read_text_marker(path: &Path) -> Result<Option<String>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(format!(
                "{} is not a regular file; remove or restore it",
                path.display()
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let text =
        std::str::from_utf8(&bytes).map_err(|_| format!("{} is not UTF-8 text", path.display()))?;
    Ok(Some(text.trim().to_owned()))
}

fn read_u64_marker(path: &Path) -> Result<Option<u64>, String> {
    let Some(trimmed) = read_text_marker(path)? else {
        return Ok(None);
    };
    let value: u64 = trimmed.parse().map_err(|_| {
        format!(
            "{} does not hold a valid leg number; remove or restore it",
            path.display()
        )
    })?;
    Ok(Some(value))
}

pub(crate) fn read_session_leg(run: &Path, agent: u32) -> Result<Option<u64>, String> {
    read_u64_marker(&session_leg_path(run, agent))
}

fn read_warned_leg(run: &Path, agent: u32) -> Result<Option<u64>, String> {
    read_u64_marker(&session_warned_path(run, agent))
}

fn read_latched_leg_reason(
    run: &Path,
    agent: u32,
    expected_leg: u64,
) -> Result<Option<LegResetReason>, String> {
    let path = session_latched_path(run, agent);
    let Some(trimmed) = read_text_marker(&path)? else {
        return Ok(None);
    };
    if trimmed.is_empty() || trimmed == "0" {
        return Ok(None);
    }
    let mut parts = trimmed.split_whitespace();
    let (Some(leg_raw), Some(reason_raw), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!(
            "{} does not hold a valid latched reset marker; remove or restore it",
            path.display()
        ));
    };
    let leg: u64 = leg_raw.parse().map_err(|_| {
        format!(
            "{} does not hold a valid latched leg number; remove or restore it",
            path.display()
        )
    })?;
    let reason = match reason_raw {
        "leg_budget" => LegResetReason::LegBudget,
        "context_window" => LegResetReason::ContextWindow,
        _ => {
            return Err(format!(
                "{} does not hold a valid latched reset reason; remove or restore it",
                path.display()
            ));
        }
    };
    if leg == expected_leg {
        Ok(Some(reason))
    } else {
        Ok(None)
    }
}

fn session_matches_expected_leg(run: &Path, agent: u32, expected_leg: u64) -> Result<bool, String> {
    assert!(expected_leg >= 1, "active leg numbers start at 1");
    Ok(read_session_leg(run, agent)?.is_none_or(|dir_leg| dir_leg == expected_leg))
}

fn write_agents_text_marker(
    run: &Path,
    prefix: &str,
    agent: u32,
    payload: &str,
) -> Result<(), String> {
    let agents_dir = run.join(AGENTS_DIRECTORY_NAME);
    directory_create(&agents_dir)?;
    ensure_owner_rwx_io(&agents_dir)
        .map_err(|error| format!("cannot prepare {}: {error}", agents_dir.display()))?;
    let dir_fd = open_dir_nofollow(&agents_dir)?;
    let name = format!("{prefix}{agent}");
    write_atomic_in_dir_nofollow(&dir_fd, &agents_dir, &name, payload.as_bytes())
}

fn write_agents_u64_marker(run: &Path, prefix: &str, agent: u32, value: u64) -> Result<(), String> {
    write_agents_text_marker(run, prefix, agent, &format!("{value}\n"))
}

fn write_session_leg_marker(run: &Path, agent: u32, leg: u64) -> Result<(), String> {
    write_agents_u64_marker(run, SESSION_LEG_FILE_PREFIX, agent, leg)
}

fn write_warned_leg_marker(run: &Path, agent: u32, leg: u64) -> Result<(), String> {
    write_agents_u64_marker(run, SESSION_WARNED_FILE_PREFIX, agent, leg)
}

fn write_latched_leg_marker(
    run: &Path,
    agent: u32,
    leg: u64,
    reason: &LegResetReason,
) -> Result<(), String> {
    assert!(leg >= 1, "active leg numbers start at 1");
    write_agents_text_marker(
        run,
        SESSION_LATCHED_FILE_PREFIX,
        agent,
        &format!("{leg} {}\n", reason.as_str()),
    )
}

fn clear_latched_leg_marker(run: &Path, agent: u32) -> Result<(), String> {
    write_agents_u64_marker(
        run,
        SESSION_LATCHED_FILE_PREFIX,
        agent,
        UNSEEDED_SESSION_LEG,
    )
}

fn write_session_leg(run: &Path, agent: u32, leg: u64) -> Result<(), String> {
    assert!(leg >= 1, "active leg numbers start at 1");
    write_session_leg_marker(run, agent, leg)
}

fn write_session_leg_unseeded(run: &Path, agent: u32) -> Result<(), String> {
    write_session_leg_marker(run, agent, UNSEEDED_SESSION_LEG)?;
    write_warned_leg_marker(run, agent, UNSEEDED_SESSION_LEG)?;
    clear_latched_leg_marker(run, agent)
}

fn retire_session_directory(run: &Path, agent: u32) -> Result<(), String> {
    let agents_dir = run.join(AGENTS_DIRECTORY_NAME);
    match std::fs::symlink_metadata(&agents_dir) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot inspect {}: {error}", agents_dir.display())),
    }
    ensure_owner_rwx_io(&agents_dir)
        .map_err(|error| format!("cannot prepare {}: {error}", agents_dir.display()))?;
    let session = session_directory(run, agent);
    let meta = match std::fs::symlink_metadata(&session) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot inspect {}: {error}", session.display())),
    };
    if !meta.file_type().is_dir() {
        match std::fs::remove_file(&session) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("cannot remove {}: {error}", session.display())),
        }
    }
    let quarantined = next_untrusted_cleanup_path(&agents_dir);
    let renamed = match std::fs::rename(&session, &quarantined) {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            let _ = chmod_dir_nofollow(&session);
            std::fs::rename(&session, &quarantined)
        }
        other => other,
    };
    match renamed {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "cannot quarantine {} to {}: {error}",
                session.display(),
                quarantined.display()
            ));
        }
    }
    assert!(
        std::fs::symlink_metadata(&session).is_err(),
        "retired session directory {} must be absent",
        session.display()
    );
    remove_untrusted_dir(&agents_dir, &quarantined, CleanupMode::Stopped)
}

fn sweep_quarantined_children(parent_dir: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(parent_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("cannot inspect {}: {error}", parent_dir.display())),
    }
    ensure_owner_rwx_io(parent_dir)
        .map_err(|error| format!("cannot prepare {}: {error}", parent_dir.display()))?;
    let entries = std::fs::read_dir(parent_dir)
        .map_err(|error| format!("cannot read {}: {error}", parent_dir.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("cannot read {}: {error}", parent_dir.display()))?;
        if let Ok(name) = entry.file_name().into_string()
            && is_untrusted_cleanup_name(&name)
        {
            remove_untrusted_dir(parent_dir, &entry.path(), CleanupMode::Stopped)?;
        }
    }
    Ok(true)
}

fn sweep_run_quarantines(run: &Path) -> Result<bool, String> {
    let has_agents = sweep_quarantined_children(&run.join(AGENTS_DIRECTORY_NAME))?;
    let _ = sweep_quarantined_children(&run.join(SUBMIT_DIRECTORY_NAME))?;
    Ok(has_agents)
}

fn sweep_agents_directory(run: &Path, expected_legs: &[u64]) -> Result<(), String> {
    if !sweep_run_quarantines(run)? {
        return Ok(());
    }
    for (index, &expected_leg) in expected_legs.iter().enumerate() {
        let agent = index as u32 + 1;
        if let Some(dir_leg) = read_session_leg(run, agent)?
            && dir_leg != expected_leg
        {
            retire_session_directory(run, agent)?;
            reset_agent_spool_directory(run, agent)?;
            write_session_leg_unseeded(run, agent)?;
        }
    }
    Ok(())
}

fn lock(run: &Path, instead: &str) -> Result<File, String> {
    let lock =
        File::open(run).map_err(|error| format!("cannot open {}: {error}", run.display()))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(format!(
            "a supervisor is already running {}; {instead}",
            run.display()
        )),
        Err(TryLockError::Error(error)) => Err(format!("cannot lock {}: {error}", run.display())),
    }
}

fn journal_append(run: &Path) -> Result<Journal, String> {
    let path = run.join(JOURNAL_FILE_NAME);
    if !path.exists() {
        return Err(format!(
            "{} never ran; start it with `smenos run`",
            run.display()
        ));
    }
    let text = text_read(&path)?;
    if !text.is_empty() && !text.ends_with('\n') {
        return Err(format!(
            "{} ends inside a line; remove its unfinished last line",
            path.display()
        ));
    }
    let file = OpenOptions::new()
        .append(true)
        .open(&path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    Ok(Journal { file })
}

const NATIVE_STATE_RELATIVE_PATH: &str = "state/state.json";

fn session_state_dir_present(session: &Path) -> Result<bool, String> {
    let state_dir = session.join("state");
    match std::fs::symlink_metadata(&state_dir) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(true),
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "{} is a symlink; session state directory must be a directory",
            state_dir.display()
        )),
        Ok(_) => Err(format!(
            "{} is not a directory; session state directory must be a directory",
            state_dir.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("cannot inspect {}: {error}", state_dir.display())),
    }
}

fn session_file_probe(path: &Path) -> Result<Option<PathBuf>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(Some(path.to_path_buf())),
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "{} is a symlink; session state files must be regular files",
            path.display()
        )),
        Ok(metadata) if metadata.file_type().is_dir() => Err(format!(
            "{} is a directory; session state files must be regular files",
            path.display()
        )),
        Ok(_) => Err(format!(
            "{} is not a regular file; session state files must be regular files",
            path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

fn session_provider(session: &Path) -> Result<Option<Provider>, String> {
    let native_state = if session_state_dir_present(session)? {
        session_file_probe(&session.join(NATIVE_STATE_RELATIVE_PATH))?
    } else {
        None
    };
    let native_config = session_file_probe(&session.join(CONFIG_FILE_NAME))?;
    let Some(path) = native_state.or(native_config) else {
        return Ok(None);
    };
    let parsed: Value = serde_json::from_slice(&file_read(&path)?)
        .map_err(|error| format!("{} is not valid JSON: {error}", path.display()))?;
    let Some(object) = parsed.as_object() else {
        return Err(format!("{} is not a JSON object", path.display()));
    };
    let provider = match object.get("provider") {
        Some(value) => serde_json::from_value::<Provider>(value.clone())
            .map_err(|error| format!("{} has an invalid provider: {error}", path.display()))?,
        None => Provider::OpenAiResponses,
    };
    Ok(Some(provider))
}

fn canonicalize_auth_file(
    auth_file: &Path,
    run: &Path,
    package: &Path,
    bwrap: Option<&Bwrap>,
) -> Result<PathBuf, String> {
    if auth_file.as_os_str().as_encoded_bytes().ends_with(b"/") || auth_file.is_dir() {
        return Err(format!(
            "auth_file {} names a directory; give a login file inside a directory of its own",
            auth_file.display()
        ));
    }
    if auth_file
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!(
            "auth_file {} contains '..'; give a clean absolute path",
            auth_file.display()
        ));
    }
    let (Some(parent), Some(file_name)) = (auth_file.parent(), auth_file.file_name()) else {
        return Err(format!(
            "auth_file {} is not in an existing directory; give the agent's login file",
            auth_file.display()
        ));
    };
    if !parent.is_dir() {
        return Err(format!(
            "auth_file {} is not in an existing directory; give the agent's login file",
            auth_file.display()
        ));
    }
    let auth_dir = parent.canonicalize().map_err(|error| {
        format!(
            "cannot resolve the directory of auth_file {}: {error}",
            auth_file.display()
        )
    })?;
    if let Some(bwrap) = bwrap {
        if auth_dir == Path::new("/") {
            return Err(format!(
                "auth_file {} is directly in /; place it in a directory of its own",
                auth_file.display()
            ));
        }
        if auth_dir.starts_with(PACKAGE_INSIDE) {
            return Err(format!(
                "auth_file {} is inside {PACKAGE_INSIDE}, which bwrap mounts for the problem package; move it to a private host directory",
                auth_file.display()
            ));
        }
        if bwrap.is_system_or_tmp(&auth_dir) {
            return Err(format!(
                "auth_file {} is inside /tmp or a sandbox-mounted system directory; move it to a private host directory",
                auth_file.display()
            ));
        }
        if run.starts_with(&auth_dir) || auth_dir.starts_with(run) {
            return Err(format!(
                "auth_file {} overlaps the run directory {}; place it in a directory of its own",
                auth_file.display(),
                run.display()
            ));
        }
        if package.starts_with(&auth_dir) || auth_dir.starts_with(package) {
            return Err(format!(
                "auth_file {} overlaps the package directory {}; place it in a directory of its own",
                auth_file.display(),
                package.display()
            ));
        }
        if let Ok(metadata) = std::fs::symlink_metadata(auth_file)
            && metadata.file_type().is_symlink()
        {
            let target = auth_file.canonicalize().map_err(|error| {
                format!(
                    "auth_file {} is a broken symlink ({error}); give the real path inside its own directory",
                    auth_file.display()
                )
            })?;
            if !target.starts_with(&auth_dir) {
                return Err(format!(
                    "auth_file {} is a symlink outside its directory {}; give the real path inside its own directory",
                    auth_file.display(),
                    auth_dir.display()
                ));
            }
        }
    }
    Ok(auth_dir.join(file_name))
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn prior(run: &Path, config: &Config, is_drain: bool) -> Result<Prior, String> {
    let journal = run.join(JOURNAL_FILE_NAME);
    let events = status::events(run)?;
    let Some((started, end)) = status::part_last(&events) else {
        return Err(format!(
            "{} has no start event, so the run never started; remove it and start the run with `smenos run`",
            journal.display()
        ));
    };
    let (Some(agents), Some(isolated), Some(sandbox)) =
        (started.agents, started.isolated, started.sandbox)
    else {
        return Err(format!(
            "the last start event of {} lacks agents, isolated or sandbox, as a run started by an earlier swarm does; add them to that event as the run had them",
            journal.display()
        ));
    };
    if config.agents < agents {
        return Err(format!(
            "agents is {} but the run had {agents}; the results and the spend of every agent stay in the run, so agents may grow, never shrink: set it to {agents} or more",
            config.agents
        ));
    }
    if config.isolated != isolated {
        return Err(format!(
            "isolated is {} but the run started with {}; its sessions hold the paths that value shows: set it back",
            json!(config.isolated),
            json!(isolated)
        ));
    }
    if config.sandbox != sandbox {
        return Err(format!(
            "sandbox is {} but the run started with {}; its sessions hold the paths that value shows: set it back",
            json!(config.sandbox),
            json!(sandbox)
        ));
    }
    if let Some(roles) = &started.roles
        && roles.len() != agents as usize
    {
        return Err(format!(
            "the last start event of {} has {} roles for {agents} agents; fix that event to list one role per agent",
            journal.display(),
            roles.len()
        ));
    }
    let mut effective_roles = started.roles.clone();
    if let Some(start_index) = events.iter().rposition(|event| event.event == EVENT_START)
        && let Some(roles) = effective_roles.as_mut()
    {
        for event in &events[start_index + 1..] {
            if (event.event == EVENT_AGENT_REPLACED || event.event == EVENT_AGENT_MODIFIED)
                && let (Some(agent), Some(role)) = (event.agent, &event.role)
                && let Some(slot) = agent
                    .checked_sub(1)
                    .and_then(|index| roles.get_mut(index as usize))
            {
                *slot = role.clone();
            }
        }
    }
    let mut current_legs = vec![1_u64; config.agents as usize];
    let mut leg_trace_offsets = vec![0_u64; config.agents as usize];
    for event in &events {
        if (event.event == EVENT_AGENT_REPLACED || event.event == EVENT_LEG_RESET)
            && let Some(agent) = event.agent
        {
            let event_name = event.event.as_str();
            if agent == 0 {
                return Err(format!(
                    "{} has a {event_name} event for agent 0",
                    journal.display()
                ));
            }
            if let Some(slot) = current_legs.get_mut(agent as usize - 1) {
                if event.event == EVENT_LEG_RESET
                    && let Some(from_leg) = event.from_leg
                    && from_leg != *slot
                {
                    return Err(format!(
                        "{} has a leg_reset event for agent {agent} with from_leg {from_leg}, expected {}",
                        journal.display(),
                        *slot
                    ));
                }
                let Some(next) = slot.checked_add(1) else {
                    return Err("agent leg counter reached maximum value".to_owned());
                };
                if let Some(recorded_leg) = event.leg
                    && recorded_leg != next
                {
                    return Err(format!(
                        "{} has a {event_name} event for agent {agent} with leg {recorded_leg}, expected {next}",
                        journal.display()
                    ));
                }
                *slot = next;
                if let Some(offset) = event.trace_offset {
                    leg_trace_offsets[agent as usize - 1] = offset;
                }
            }
        }
    }
    if !is_drain {
        let current_roles = config.role_names();
        for number in 1..=agents {
            let expected_leg = current_legs[number as usize - 1];
            if !session_directory(run, number).is_dir()
                || !session_matches_expected_leg(run, number, expected_leg)?
            {
                continue;
            }
            let old_role = effective_roles
                .as_ref()
                .and_then(|roles| roles.get(number as usize - 1))
                .map(String::as_str);
            let new_role = current_roles
                .as_ref()
                .and_then(|roles| roles.get(number as usize - 1))
                .map(String::as_str);
            match (old_role, new_role) {
                (Some(old), Some(new)) if old != new => {
                    return Err(format!(
                        "agent {number} ran as role \"{old}\" and is now \"{new}\"; append new agents at the end of roles, or run `smenos replace {} {number}` first",
                        run.display()
                    ));
                }
                (Some(old), None) => {
                    return Err(format!(
                        "agent {number} ran as role \"{old}\" and now has no role; keep its role in roles, or run `smenos replace {} {number}` first",
                        run.display()
                    ));
                }
                (None, Some(new)) => {
                    return Err(format!(
                        "agent {number} ran without a role and is now \"{new}\"; omit roles, or run `smenos replace {} {number}` first",
                        run.display()
                    ));
                }
                (Some(_), Some(_)) | (None, None) => {}
            }
        }
        for number in 1..=config.agents {
            let session = session_directory(run, number);
            let expected_leg = current_legs[number as usize - 1];
            if !session.is_dir() || !session_matches_expected_leg(run, number, expected_leg)? {
                continue;
            }
            let Some(old_provider) = session_provider(&session)? else {
                continue;
            };
            let new_native = config.runner_for_agent(number);
            if old_provider != new_native.provider {
                return Err(format!(
                    "agent {number} ran with provider \"{}\" and is now \"{}\"; keep its provider, or run `smenos replace {} {number}` first",
                    old_provider.as_str(),
                    new_native.provider.as_str(),
                    run.display()
                ));
            }
        }
    }
    let referee_spent = referee_spend_total(run, &events)?;
    let results = results::read_all(run)?;
    let result_authors: BTreeMap<u64, (Option<u32>, Option<u64>)> = results
        .iter()
        .map(|r| (r.number, (r.agent, r.leg)))
        .collect();
    let mut replay_legs = vec![1_u64; config.agents as usize];
    let mut pool_consecutive_stalls = 0_u32;
    let mut baton_advance_epoch = 0_u64;
    let mut leg_seed_baton_epochs = vec![0_u64; config.agents as usize];
    let mut known_agents = 0_usize;
    let mut consecutive_stalls = vec![0_u32; config.agents as usize];
    let mut leg_advanced_batons = vec![false; config.agents as usize];
    let mut leg_cap_warnings = vec![None; config.agents as usize];
    let mut prev_record: Option<u64> = None;
    let mut prev_standing_set: HashSet<u64> = HashSet::new();
    let mut last_result_number: Option<u64> = None;
    let mut leg_submissions = vec![0_u64; config.agents as usize];
    let mut seen_submissions = HashSet::new();
    let mut unjudged = VecDeque::new();
    let mut submissions = STARTING_RECORD_NUMBER;
    let mut record = None;
    let mut frontier = Vec::new();
    let mut catalog = Vec::new();
    for event in &events {
        match event.event.as_str() {
            EVENT_START => {
                last_result_number = None;
                if !event.drain
                    && let Some(part_agents) = event.agents
                {
                    let count = (part_agents as usize).min(config.agents as usize);
                    if count > known_agents {
                        for slot in &mut leg_seed_baton_epochs[known_agents..count] {
                            *slot = baton_advance_epoch;
                        }
                        known_agents = count;
                    }
                }
            }
            EVENT_RESULT => {
                last_result_number = event.number;
            }
            EVENT_SUBMISSION => {
                let (Some(number), Some(agent)) = (event.number, event.agent) else {
                    return Err(format!(
                        "{} has a submission event without a number or an agent",
                        journal.display()
                    ));
                };
                if number == 0 {
                    return Err(format!(
                        "{} has a submission event with number 0; submission numbers start at 1",
                        journal.display()
                    ));
                };
                if !seen_submissions.insert(number) {
                    return Err(format!(
                        "{} has duplicate submission event for number {number}; remove the duplicate event",
                        journal.display()
                    ));
                }
                let (Some(leg), Some(leg_number)) = (event.leg, event.leg_number) else {
                    return Err(format!(
                        "{} has a submission event for number {number} without leg or leg_number",
                        journal.display()
                    ));
                };
                if leg == 0 || leg_number == 0 {
                    return Err(format!(
                        "{} has a submission event for number {number} with zero leg or leg_number; leg and leg_number start at 1",
                        journal.display()
                    ));
                }
                submissions = submissions.max(number);
                if let Some(index) = agent.checked_sub(1).map(|idx| idx as usize)
                    && current_legs.get(index) == Some(&leg)
                {
                    leg_submissions[index] = leg_submissions[index].max(leg_number);
                }
                if results.iter().all(|result| result.number != number) {
                    unjudged.push_back(Accepted {
                        number,
                        agent,
                        leg,
                        leg_number,
                        files: files_regular(&files_directory(run, Some(agent), number)),
                    });
                }
            }
            EVENT_RECORD => {
                record = event.number;
                if let Some(num) = event.number
                    && prev_record != Some(num)
                {
                    prev_record = Some(num);
                    if Some(num) == last_result_number
                        && let Some(&(Some(ag), Some(sub_leg))) = result_authors.get(&num)
                    {
                        pool_consecutive_stalls = 0;
                        baton_advance_epoch = baton_advance_epoch.saturating_add(1);
                        if let Some(idx) = ag.checked_sub(1).map(|i| i as usize)
                            && idx < config.agents as usize
                        {
                            consecutive_stalls[idx] = 0;
                            if replay_legs[idx] == sub_leg {
                                leg_advanced_batons[idx] = true;
                            }
                        }
                    }
                }
            }
            EVENT_RECORD_NONE => {
                record = None;
                prev_record = None;
            }
            EVENT_FRONTIER => {
                let Some(numbers) = &event.numbers else {
                    return Err(format!(
                        "{} has a frontier event without numbers",
                        journal.display()
                    ));
                };
                for &num in numbers {
                    if !prev_standing_set.contains(&num)
                        && Some(num) == last_result_number
                        && let Some(&(Some(ag), Some(sub_leg))) = result_authors.get(&num)
                    {
                        pool_consecutive_stalls = 0;
                        baton_advance_epoch = baton_advance_epoch.saturating_add(1);
                        if let Some(idx) = ag.checked_sub(1).map(|i| i as usize)
                            && idx < config.agents as usize
                        {
                            consecutive_stalls[idx] = 0;
                            if replay_legs[idx] == sub_leg {
                                leg_advanced_batons[idx] = true;
                            }
                        }
                    }
                }
                prev_standing_set = numbers.iter().copied().collect();
                frontier = numbers.clone();
            }
            EVENT_CATALOG => {
                let Some(numbers) = &event.numbers else {
                    return Err(format!(
                        "{} has a catalog event without numbers",
                        journal.display()
                    ));
                };
                for &num in numbers {
                    if !prev_standing_set.contains(&num)
                        && Some(num) == last_result_number
                        && let Some(&(Some(ag), Some(sub_leg))) = result_authors.get(&num)
                    {
                        pool_consecutive_stalls = 0;
                        baton_advance_epoch = baton_advance_epoch.saturating_add(1);
                        if let Some(idx) = ag.checked_sub(1).map(|i| i as usize)
                            && idx < config.agents as usize
                        {
                            consecutive_stalls[idx] = 0;
                            if replay_legs[idx] == sub_leg {
                                leg_advanced_batons[idx] = true;
                            }
                        }
                    }
                }
                prev_standing_set = numbers.iter().copied().collect();
                catalog = numbers.clone();
            }
            EVENT_LEG_CAP_WARNING => {
                if let Some(ag) = event.agent
                    && let Some(idx) = ag.checked_sub(1).map(|i| i as usize)
                    && idx < config.agents as usize
                    && event
                        .leg
                        .is_none_or(|recorded| recorded == replay_legs[idx])
                {
                    let reason = event
                        .reason
                        .clone()
                        .unwrap_or_else(|| "leg_budget".to_owned());
                    let percent = event.percent.unwrap_or(85);
                    leg_cap_warnings[idx] = Some((reason, percent));
                }
            }
            EVENT_LEG_RESET => {
                if let Some(ag) = event.agent
                    && let Some(idx) = ag.checked_sub(1).map(|i| i as usize)
                    && idx < config.agents as usize
                {
                    let baton_moved_since_seed = leg_seed_baton_epochs[idx] != baton_advance_epoch;
                    if !leg_advanced_batons[idx] {
                        if !baton_moved_since_seed {
                            pool_consecutive_stalls = pool_consecutive_stalls.saturating_add(1);
                        }
                        consecutive_stalls[idx] = consecutive_stalls[idx].saturating_add(1);
                    }
                    leg_advanced_batons[idx] = false;
                    leg_cap_warnings[idx] = None;
                    leg_seed_baton_epochs[idx] = baton_advance_epoch;
                    replay_legs[idx] = replay_legs[idx].saturating_add(1);
                }
            }
            EVENT_AGENT_REPLACED => {
                if let Some(ag) = event.agent
                    && let Some(idx) = ag.checked_sub(1).map(|i| i as usize)
                    && idx < config.agents as usize
                {
                    leg_advanced_batons[idx] = false;
                    leg_cap_warnings[idx] = None;
                    leg_seed_baton_epochs[idx] = baton_advance_epoch;
                    replay_legs[idx] = replay_legs[idx].saturating_add(1);
                }
            }
            _ => {}
        }
    }
    let starts = (1..=config.agents)
        .map(|agent| {
            events
                .iter()
                .filter(|event| event.event == EVENT_AGENT_START && event.agent == Some(agent))
                .count() as u64
        })
        .collect();
    let last_event_at = events
        .iter()
        .rposition(|event| event.event == EVENT_START)
        .and_then(|start| {
            events[start..]
                .iter()
                .rfind(|event| !(event.event == EVENT_AGENT_REPLACED && !event.live))
                .map(|event| event.at)
        });
    let ended = end.is_some();
    let start_count = events
        .iter()
        .filter(|event| event.event == EVENT_START)
        .count() as u64;
    assert!(start_count >= 1, "prior run has at least one start event");
    Ok(Prior {
        ended,
        start_count,
        agents,
        effective_roles,
        events,
        last_event_at,
        starts,
        current_legs,
        leg_trace_offsets,
        leg_submissions,
        pool_consecutive_stalls,
        baton_advance_epoch,
        leg_seed_baton_epochs,
        consecutive_stalls,
        leg_advanced_batons,
        leg_cap_warnings,
        referee_spent,
        submissions,
        unjudged,
        record,
        frontier,
        catalog,
        results,
    })
}

fn link(run: &Path, executable: &Path, name: &str) -> Result<(), String> {
    let path = run.join(BIN_DIRECTORY_NAME).join(name);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot replace {}: {error}", path.display())),
    }
    std::os::unix::fs::symlink(executable, &path)
        .map_err(|error| format!("cannot link {}: {error}", path.display()))
}

impl Setup {
    fn expose_live_baton(&self) -> bool {
        !self.config.isolated
            && !(self.config.relay.is_some()
                && matches!(
                    self.package.judge.objective,
                    Objective::SingleDirection { .. }
                ))
    }

    fn package_seen(&self) -> &Path {
        match self.config.sandbox {
            SandboxMode::Bwrap => Path::new(PACKAGE_INSIDE),
            SandboxMode::None => &self.package.directory,
        }
    }

    fn task(&self, agent: u32, hints: &LegTaskHints) -> String {
        let config = &self.config;
        let run = &self.run;
        let operating_principle = self.operating_principle.as_deref();
        let role = self.effective_role(agent);
        let auto_replace_clause = if config.max_pending_per_agent == 1 {
            "if you already have an unstarted queued submission, it is automatically retracted and replaced"
                .to_owned()
        } else {
            format!(
                "once you have {} unstarted queued submissions, your oldest unstarted queued submission is automatically retracted and replaced",
                config.max_pending_per_agent
            )
        };
        let submit_fact = format!(
            "- `{SUBMIT_COMMAND} <file>...` sends files to the judge as one submission, prints its number and returns at once ({auto_replace_clause}); the verdict arrives in your inbox and is listed by `{RESULTS_COMMAND}`."
        );
        let retract_fact = format!(
            "- `{RETRACT_COMMAND} <n>` retracts one of your own unstarted queued submissions from this leg before judging begins; `{SUBMIT_COMMAND} --replaces <n> <file>...` queues a new submission and retracts `<n>` if still unstarted."
        );
        let results_fact = format!(
            "- `{RESULTS_COMMAND}` lists your settled submissions from this leg, newest first."
        );
        let end_fact = format!(
            "- Every agent is stopped when the run ends. Every submission whose files `{SUBMIT_COMMAND}` has copied by then and that was not retracted is still judged."
        );
        let work = session_directory(run, agent).join(WORK_DIRECTORY_NAME);
        let work_fact = match config.sandbox {
            SandboxMode::Bwrap => format!(
                "- Commands start in {}. Keep your files there or in {SANDBOX_TMP}.",
                work.display()
            ),
            SandboxMode::None => format!(
                "- Commands start in {}. Keep your files there.",
                work.display()
            ),
        };
        let mut facts = vec![
            format!(
                "- The problem package is in {}.",
                self.package_seen().display()
            ),
            work_fact,
            submit_fact,
            retract_fact,
            results_fact,
            end_fact,
        ];
        if config.end_warning_minutes > 0.0 {
            facts.push(format!(
                "- A message arrives in your inbox when {} min of the run are left.",
                config.end_warning_minutes
            ));
        }
        facts.push(if config.continue_minutes_min >= config.minutes {
            "- A reply without a tool call ends your work: no message tells you to continue."
                .to_owned()
        } else if config.continue_minutes_min > 0.0 {
            format!(
                "- A reply without a tool call does not end your work: a message then tells you to continue, until the last {} min of the run.",
                config.continue_minutes_min
            )
        } else {
            "- A reply without a tool call does not end your work: a message then tells you to continue."
                .to_owned()
        });
        if config.sandbox == SandboxMode::Bwrap {
            facts.push(
                "- A job you leave running in the background is stopped when you reply without a tool call."
                    .to_owned(),
            );
        }
        facts.push(
            "- Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it."
                .to_owned(),
        );
        if self.expose_live_baton() {
            let baton_fact = match &self.package.judge.objective {
                Objective::SingleDirection { .. } => format!(
                    "- The current record metadata ({RECORD_FILE_NAME}) and winning files are read-only in {}.",
                    run.join(RECORD_DIRECTORY_NAME).display()
                ),
                Objective::ParetoFrontier { .. } => format!(
                    "- The current non-dominated frontier metadata ({FRONTIER_FILE_NAME}) and entry directories (<id>/) are read-only in {}.",
                    run.join(FRONTIER_DIRECTORY_NAME).display()
                ),
                Objective::Catalog => format!(
                    "- The current catalog of accepted findings ({CATALOG_FILE_NAME}) and entry directories (<id>/) are read-only in {}. Check dedup_key entries in {CATALOG_FILE_NAME} first to avoid duplicate work; inspect an entry directory only when challenging or extending it.",
                    run.join(CATALOG_DIRECTORY_NAME).display()
                ),
            };
            facts.push(baton_fact);
        }
        if let Some(seeded_line) = &hints.seeded_line {
            facts.push(seeded_line.clone());
        }
        if let Some(stretch_line) = &hints.stretch_line {
            facts.push(stretch_line.clone());
        }
        let cpus = std::thread::available_parallelism()
            .map(NonZeroUsize::get)
            .unwrap_or(1);
        facts.push(format!("- The machine has {cpus} CPUs."));
        if let Some(bytes) = config.agent_memory_bytes {
            let limit = if bytes >= BYTES_PER_MIB {
                format!("{} MiB of memory ({bytes} bytes)", bytes / BYTES_PER_MIB)
            } else {
                format!("{bytes} bytes of memory")
            };
            facts.push(format!(
                "- Each agent is limited to {limit}; a process that exceeds it is killed."
            ));
        }
        let mut task = format!(
            "{}\n\n## Facts\n\n{}\n",
            self.package.problem.trim_end(),
            facts.join("\n")
        );
        if let Some(principle) = operating_principle {
            task.push_str("\n## Operating principle\n\n");
            task.push_str(principle.trim());
            task.push('\n');
        }
        if let Some((_, Some(brief))) = role {
            task.push_str("\n## Brief\n\n");
            task.push_str(brief.trim());
            task.push('\n');
        }
        task
    }

    fn session_create_dirs(&self, agent: u32) -> Result<(), String> {
        let session = session_directory(&self.run, agent);
        for name in [
            WORK_DIRECTORY_NAME,
            INBOX_DIRECTORY_NAME,
            HOME_DIRECTORY_NAME,
            TMP_DIRECTORY_NAME,
        ] {
            directory_create(&session.join(name))?;
        }
        Ok(())
    }

    fn session_create_with_hints(&self, agent: u32, hints: &LegTaskHints) -> Result<(), String> {
        self.session_create_dirs(agent)?;
        self.session_refresh_with_hints(agent, hints)?;
        Ok(())
    }

    fn session_refresh_with_hints(&self, agent: u32, hints: &LegTaskHints) -> Result<bool, String> {
        let session = session_directory(&self.run, agent);
        let session_dir = open_dir_nofollow(&session)?;
        let native = self.effective_runner(agent);
        let Some(prompt) = self.prompt.as_deref() else {
            unreachable!("validated run has agent_prompt");
        };
        write_atomic_in_dir_nofollow(
            &session_dir,
            &session,
            CONFIG_FILE_NAME,
            self.config.agent_config(&native).to_string().as_bytes(),
        )?;
        write_atomic_in_dir_nofollow(&session_dir, &session, PROMPT_FILE_NAME, prompt.as_bytes())?;
        let next_task = self.task(agent, hints);
        let changed = match read_regular_at_capped(
            &session_dir,
            &session,
            TASK_FILE_NAME,
            LIVE_TASK_READ_BYTES_MAX,
        )? {
            Some(previous) => previous != next_task.as_bytes(),
            None => true,
        };
        write_atomic_in_dir_nofollow(&session_dir, &session, TASK_FILE_NAME, next_task.as_bytes())?;
        Ok(changed)
    }

    fn command(&self, agent: u32, unit: Option<&str>) -> Result<Command, String> {
        let run = &self.run;
        let session = session_directory(run, agent);
        let work = session.join(WORK_DIRECTORY_NAME);
        let bin = run.join(BIN_DIRECTORY_NAME);
        let agent_value = agent.to_string();
        let package = self.package_seen();
        let native = self.effective_runner(agent);
        let Some(launch) = &self.launch else {
            unreachable!("validated run has agent launch");
        };
        let (program, built_in) = match launch {
            AgentLaunch::BuiltIn => (self.executable.as_path(), true),
            AgentLaunch::Custom(custom) => (custom.as_path(), false),
        };
        let mut command = match self.config.sandbox {
            SandboxMode::None => {
                let mut path = vec![bin];
                if let Some(inherited) = std::env::var_os("PATH") {
                    path.extend(std::env::split_paths(&inherited));
                }
                let Ok(path) = std::env::join_paths(path) else {
                    return Err(format!(
                        "{} holds a colon, so it cannot be on PATH; move the run directory",
                        run.display()
                    ));
                };
                let mut command = match &self.memory {
                    Some(limit) => limit.command_in_unit(program, unit),
                    None => Command::new(program),
                };
                if built_in {
                    command.arg("agent");
                }
                command
                    .arg("run")
                    .arg(&session)
                    .env("PATH", path)
                    .env(RUN_VARIABLE, run)
                    .env(PACKAGE_VARIABLE, package)
                    .env(AGENT_VARIABLE, &agent_value);
                scrub_proxy_env(&mut command);
                command
            }
            SandboxMode::Bwrap => {
                let Some(bwrap) = &self.bwrap else {
                    unreachable!("bwrap was probed for sandboxed agents");
                };
                let Some(proxy) = &self.proxy else {
                    unreachable!("bwrap agent runs with a host proxy");
                };
                let home = session.join(HOME_DIRECTORY_NAME);
                let tmp = session.join(TMP_DIRECTORY_NAME);
                let mut binds = package_binds_for_agent(&self.package.directory)?;
                binds.extend([
                    Bind::read_only(bin.clone()),
                    Bind::read_only(self.executable.clone()),
                    Bind::read_write(session.clone()),
                    Bind::read_write(spool::directory(run, agent)),
                ]);
                if self.expose_live_baton() {
                    binds.push(Bind::read_only(
                        run.join(self.package.judge.objective.baton_directory_name()),
                    ));
                }
                binds.push(Bind::read_only_mapped(
                    proxy.socket_for_agent(agent).to_path_buf(),
                    PathBuf::from(PROXY_SOCKET_INSIDE),
                ));
                if !built_in && program != self.executable.as_path() {
                    binds.push(Bind::read_only(program.to_path_buf()));
                }
                let env = [
                    ("HOME", home.as_os_str()),
                    (RUN_VARIABLE, run.as_os_str()),
                    (PACKAGE_VARIABLE, package.as_os_str()),
                    (AGENT_VARIABLE, OsStr::new(&agent_value)),
                ];
                let confinement = Confinement {
                    binds,
                    tmp: &tmp,
                    workdir: &work,
                    path_first: Some(&bin),
                };
                let built_in_args = [OsStr::new("agent"), OsStr::new("run"), session.as_os_str()];
                let custom_args = [OsStr::new("run"), session.as_os_str()];
                let arguments: &[&OsStr] = if built_in {
                    &built_in_args
                } else {
                    &custom_args
                };
                if native.allow_host_network {
                    bwrap.command_with_host_network(
                        confinement,
                        &env,
                        self.memory.as_ref(),
                        unit,
                        program,
                        arguments,
                    )?
                } else {
                    bwrap.command(
                        confinement,
                        &env,
                        self.memory.as_ref(),
                        unit,
                        program,
                        arguments,
                    )?
                }
            }
        };
        let session_dir = open_dir_nofollow(&session)?;
        let output = open_append_regular_in_dir_nofollow(&session_dir, &session, OUTPUT_FILE_NAME)?;
        let trace_path = run
            .join(TRACES_DIRECTORY_NAME)
            .join(format!("{agent}.jsonl"));
        let trace = trace_open(&trace_path)
            .map_err(|error| format!("cannot open {}: {error}", trace_path.display()))?;
        command
            .current_dir(&work)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(trace)
            .stderr(output);
        Ok(command)
    }
}

fn backoff_wait_seconds(wait_base: u64, streak: u32) -> u64 {
    assert!(wait_base > 0, "backoff requires a positive wait base");
    assert!(streak > 0, "backoff requires a positive streak");
    let shift = (streak - 1).min(CONTINUE_BACKOFF_MAX_SHIFT);
    wait_base.saturating_mul(1_u64 << shift)
}

fn inbox_put_to(agent: &Agent, kind: &str, text: &str) -> Result<(), String> {
    let _session_dir = open_dir_nofollow(&agent.session)?;
    let inbox = agent.session.join(INBOX_DIRECTORY_NAME);
    let inbox_dir = open_dir_nofollow(&inbox)?;
    let name = format!("{}-{kind}.md", since_epoch().as_nanos());
    write_atomic_in_dir_nofollow(&inbox_dir, &inbox, &name, text.as_bytes())
}

fn leg_cap_warning_message(reason: &str, percent: u64) -> String {
    let resource = if reason == "context_window" {
        "context window"
    } else {
        "budget"
    };
    format!(
        "This leg has used {percent}% of its {resource} and resets at 100%, wiping your working directory; submit any verified work now with `{SUBMIT_COMMAND} <file>...`.\n"
    )
}

fn sweep_inbox_atomic_temp_files(session: &Path) {
    let Ok(_session_dir) = open_dir_nofollow(session) else {
        return;
    };
    let inbox = session.join(INBOX_DIRECTORY_NAME);
    let Ok(inbox_dir) = open_dir_nofollow(&inbox) else {
        return;
    };
    if let Ok(entries) = read_dir_at(&inbox_dir, &inbox) {
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string()
                && is_atomic_write_temp_name(&name)
            {
                let child = proc_fd_child_path(&inbox_dir, &name);
                if std::fs::symlink_metadata(&child).is_ok_and(|meta| meta.file_type().is_file()) {
                    let _ = std::fs::remove_file(&child);
                }
            }
        }
    }
}

fn write_leg_cap_warning_inbox_idempotent(
    session: &Path,
    leg: u64,
    text: &str,
) -> Result<(), String> {
    let _session_dir = open_dir_nofollow(session)?;
    let inbox = session.join(INBOX_DIRECTORY_NAME);
    let inbox_dir = open_dir_nofollow(&inbox)?;
    let target_name = format!("{leg}-{EVENT_LEG_CAP_WARNING}.md");
    write_atomic_in_dir_nofollow(&inbox_dir, &inbox, &target_name, text.as_bytes())?;
    let suffix = format!("-{EVENT_LEG_CAP_WARNING}.md");
    if let Ok(entries) = read_dir_at(&inbox_dir, &inbox) {
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string()
                && name != target_name
                && (name.ends_with(&suffix) || is_atomic_write_temp_name(&name))
            {
                let child = proc_fd_child_path(&inbox_dir, &name);
                if std::fs::symlink_metadata(&child).is_ok_and(|meta| meta.file_type().is_file()) {
                    let _ = std::fs::remove_file(&child);
                }
            }
        }
    }
    Ok(())
}

fn remove_delivered_leg_cap_warnings_from_inbox(session: &Path) {
    let Ok(_session_dir) = open_dir_nofollow(session) else {
        return;
    };
    let inbox = session.join(INBOX_DIRECTORY_NAME);
    let Ok(inbox_dir) = open_dir_nofollow(&inbox) else {
        return;
    };
    let suffix = format!("-{EVENT_LEG_CAP_WARNING}.md");
    if let Ok(entries) = read_dir_at(&inbox_dir, &inbox) {
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string()
                && (name.ends_with(&suffix) || is_atomic_write_temp_name(&name))
            {
                let child = proc_fd_child_path(&inbox_dir, &name);
                if std::fs::symlink_metadata(&child).is_ok_and(|meta| meta.file_type().is_file()) {
                    let _ = std::fs::remove_file(&child);
                }
            }
        }
    }
}

fn reconcile_leg_cap_warning_inbox(
    run: &Path,
    agent: u32,
    leg: u64,
    session: &Path,
    expected_warning: Option<(&str, u64)>,
) -> Result<(), String> {
    if session_transcript_has_leg_cap_warning(session) {
        remove_delivered_leg_cap_warnings_from_inbox(session);
        if read_warned_leg(run, agent)? != Some(leg) {
            write_warned_leg_marker(run, agent, leg)?;
        }
        return Ok(());
    }
    if let Some((reason, percent)) = expected_warning
        && read_warned_leg(run, agent)? != Some(leg)
    {
        let text = leg_cap_warning_message(reason, percent);
        write_leg_cap_warning_inbox_idempotent(session, leg, &text)?;
        write_warned_leg_marker(run, agent, leg)?;
    }
    Ok(())
}

fn session_transcript_has_leg_cap_warning(session: &Path) -> bool {
    let Ok(session_dir) = open_dir_nofollow(session) else {
        return false;
    };
    let path = proc_fd_child_path(&session_dir, TRANSCRIPT_FILE_NAME);
    let Ok(file) = open_regular_nofollow(&path) else {
        return false;
    };
    let marker = format!(
        "wiping your working directory; submit any verified work now with `{SUBMIT_COMMAND} <file>...`."
    );
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            return false;
        };
        if line.contains(&marker) {
            return true;
        }
    }
    false
}

fn read_existing_task_hints(session: &Path) -> Result<LegTaskHints, String> {
    let Ok(session_dir) = open_dir_nofollow(session) else {
        return Ok(LegTaskHints::default());
    };
    let Some(bytes) = read_regular_at_capped(
        &session_dir,
        session,
        TASK_FILE_NAME,
        LIVE_TASK_READ_BYTES_MAX,
    )?
    else {
        return Ok(LegTaskHints::default());
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(LegTaskHints::default());
    };
    let mut hints = LegTaskHints::default();
    for line in text.lines() {
        if line.starts_with("- Your working directory was seeded with ") {
            hints.seeded_line = Some(line.to_owned());
        } else if line.starts_with("- Stretch target for this leg: ") {
            hints.stretch_line = Some(line.to_owned());
        }
    }
    Ok(hints)
}

fn inbox_deliver(agent: &mut Agent, kind: &str, text: &str) -> Result<(), String> {
    if !agent.has_session {
        return Ok(());
    }
    inbox_put_to(agent, kind, text)?;
    agent.continue_streak = 0;
    match &mut agent.life {
        Life::WaitingContinue { after } => *after = Instant::now(),
        Life::WaitingRefereeContinue { after } => *after = None,
        _ => {}
    }
    Ok(())
}

fn continue_notice(config: &Config, default: &str) -> String {
    match config.continue_message_text() {
        Some(message) => message,
        None => default.to_owned(),
    }
}

fn continue_notice_with_prefix(config: &Config, prefix: &str) -> String {
    assert!(
        prefix.ends_with('\n'),
        "continue notice prefix ends with newline"
    );
    match config.continue_message_text() {
        Some(message) => format!("{prefix}{message}"),
        None => prefix.to_owned(),
    }
}

fn stop_running_agent(
    memory: Option<&MemoryLimit>,
    number: u32,
    mut running: Running,
) -> Result<(), String> {
    if let (Some(memory), Some(unit)) = (memory, running.unit.as_deref()) {
        memory.kill_unit(unit);
    }
    group_kill(running.child.id())?;
    running
        .child
        .wait()
        .map_err(|error| format!("cannot wait for agent {number}: {error}"))?;
    Ok(())
}

impl Supervisor {
    fn agent_journal_read(&mut self, index: usize) -> Result<(), String> {
        if !self.agents[index].has_session {
            return Ok(());
        }
        let number = self.agents[index].number;
        for error in self.agents[index].journal.read()? {
            self.journal.event(json!({
                "event": "agent_journal_rejected",
                "agent": number,
                "error": error,
            }))?;
        }
        Ok(())
    }

    fn agent_start(&mut self, index: usize) -> Result<(), String> {
        assert_eq!(
            self.phase,
            Phase::Running,
            "agents are only started while running"
        );
        self.agent_journal_read(index)?;
        self.agents[index].journal.mark_process_start()?;
        let number = self.agents[index].number;
        if self.setup.config.relay.is_some() && self.agents[index].has_session {
            reconcile_leg_cap_warning_inbox(
                &self.setup.run,
                number,
                self.agents[index].current_leg,
                &self.agents[index].session,
                None,
            )?;
        }
        let unit = self.setup.memory.as_ref().map(|_| next_agent_unit_name());
        let mut command = self.setup.command(number, unit.as_deref())?;
        let output_path = self.agents[index].session.join(OUTPUT_FILE_NAME);
        let output = File::open(&output_path);
        let (output, output_start) = output
            .and_then(|output| {
                let length = output.metadata()?.len();
                Ok((output, length))
            })
            .map_err(|error| format!("cannot read {}: {error}", output_path.display()))?;
        let Some(launch_program) = self.setup.launch_program() else {
            unreachable!("validated run has agent launch");
        };
        let child = command.spawn().map_err(|error| {
            format!(
                "cannot start agent {number} with {}: {error}",
                launch_program.display()
            )
        })?;
        let agent = &mut self.agents[index];
        agent.starts += 1;
        agent.life = Life::Running(Running {
            child,
            unit,
            output,
            output_start,
            started_at: Instant::now(),
            start_tool_calls: agent.journal.tool_calls,
        });
        self.journal.event(json!({
            "event": EVENT_AGENT_START,
            "agent": number,
            "start": agent.starts,
        }))
    }

    fn agent_exited(&mut self, index: usize, status: ExitStatus) -> Result<Option<Reason>, String> {
        let Life::Running(mut running) =
            std::mem::replace(&mut self.agents[index].life, Life::Ended)
        else {
            unreachable!("only a running agent exits");
        };
        self.agent_journal_read(index)?;
        let number = self.agents[index].number;
        let fresh_rejected = status.code() == Some(AGENT_FAILED_STATUS)
            && self.agents[index].journal.ended_rejected();
        self.agents[index].journal.clear_last_end();
        let now = Instant::now();
        let left = self.deadline.saturating_duration_since(now);
        let mut window_restarts = None;
        let then = match status.code() {
            Some(AGENT_REPLIED_STATUS) if left < self.setup.config.continue_min() => EXIT_FINISHED,
            Some(AGENT_REPLIED_STATUS) => EXIT_CONTINUE,
            Some(AGENT_USAGE_LIMIT_STATUS) => EXIT_USAGE_LIMIT,
            Some(AGENT_FAILED_STATUS) if fresh_rejected => EXIT_REJECTED,
            Some(_) | None => {
                let window = self.setup.config.restart_window();
                let restart_times = &mut self.agents[index].restart_times;
                while restart_times
                    .front()
                    .is_some_and(|&oldest| now.saturating_duration_since(oldest) >= window)
                {
                    restart_times.pop_front();
                }
                let allowed = u64::from(self.setup.config.restarts_max);
                let then = if (restart_times.len() as u64) < allowed {
                    restart_times.push_back(now);
                    EXIT_RESTART
                } else {
                    EXIT_ENDED
                };
                assert!(
                    (restart_times.len() as u64) <= allowed,
                    "granted restarts within window never exceed restarts_max"
                );
                window_restarts = Some(restart_times.len());
                then
            }
        };
        let wait_base = self.setup.config.continue_wait_seconds;
        let turn_tool_calls = self.agents[index]
            .journal
            .tool_calls
            .saturating_sub(running.start_tool_calls);
        let wait_seconds = match then {
            EXIT_CONTINUE => {
                self.agents[index].unhealthy_streak = 0;
                let elapsed = now.saturating_duration_since(running.started_at);
                let rapid_or_idle = elapsed
                    < Duration::from_secs(wait_base.saturating_mul(CONTINUE_RAPID_FACTOR))
                    || turn_tool_calls == 0;
                if wait_base > 0 && rapid_or_idle {
                    let agent = &mut self.agents[index];
                    agent.continue_streak = agent.continue_streak.saturating_add(1);
                    Some(backoff_wait_seconds(wait_base, agent.continue_streak))
                } else {
                    self.agents[index].continue_streak = 0;
                    None
                }
            }
            EXIT_RESTART => {
                self.agents[index].continue_streak = 0;
                let elapsed = now.saturating_duration_since(running.started_at);
                let rapid_or_idle = elapsed
                    < Duration::from_secs(wait_base.saturating_mul(CONTINUE_RAPID_FACTOR))
                    || turn_tool_calls == 0;
                if wait_base > 0 {
                    let agent = &mut self.agents[index];
                    if !rapid_or_idle {
                        agent.unhealthy_streak = 0;
                    }
                    agent.unhealthy_streak = agent.unhealthy_streak.saturating_add(1);
                    Some(backoff_wait_seconds(wait_base, agent.unhealthy_streak))
                } else {
                    self.agents[index].unhealthy_streak = 0;
                    None
                }
            }
            EXIT_FINISHED | EXIT_ENDED | EXIT_REJECTED | EXIT_USAGE_LIMIT => {
                self.agents[index].continue_streak = 0;
                self.agents[index].unhealthy_streak = 0;
                None
            }
            _ => unreachable!("every exit outcome is handled"),
        };
        let mut event = json!({
            "event": "agent_exit",
            "agent": number,
            "exit": status.code(),
            "signal": status.signal(),
            "then": then,
        });
        if let Some(count) = window_restarts {
            event["window_restarts"] = json!(count);
        }
        if let Some(delay) = wait_seconds {
            event["wait_seconds"] = json!(delay);
        }
        let mut output_last_line = None;
        if status.code() != Some(AGENT_REPLIED_STATUS) {
            output_last_line = running
                .output_last_line()
                .map_err(|error| format!("cannot read the output of agent {number}: {error}"))?;
            event["output_last_line"] = json!(output_last_line);
        }
        self.journal.event(event)?;
        match then {
            EXIT_USAGE_LIMIT => {
                return self.handle_usage_limit(index, output_last_line);
            }
            EXIT_CONTINUE => {
                let wait_after = wait_seconds.map(|delay| {
                    now.checked_add(Duration::from_secs(delay))
                        .unwrap_or(self.deadline)
                });
                if self.setup.config.relay.is_some() {
                    self.spool_accept()?;
                    if self.spend()? >= self.budget_dollars {
                        self.agents[index].life = Life::WaitingContinue {
                            after: wait_after.unwrap_or(now),
                        };
                        return Ok(None);
                    }
                    if let Some(hard_reason) = self.pending_hard_leg_cap_reason(index)? {
                        self.reset_agent_leg(index, hard_reason)?;
                        return Ok(None);
                    }
                    let leg_total_tool_calls = self.agents[index].journal.tool_calls;
                    if self.agents[index].leg_resumed
                        && turn_tool_calls == 0
                        && !self.has_unsettled_submission(number, self.agents[index].current_leg)
                    {
                        let preserve_streak = (leg_total_tool_calls == 0)
                            .then_some(self.agents[index].continue_streak);
                        self.reset_agent_leg(index, LegResetReason::IdleTurn)?;
                        if let Some(streak) = preserve_streak {
                            self.agents[index].continue_streak = streak;
                        }
                        return Ok(None);
                    }
                    self.leg_cap_warn(index)?;
                    if self.agents[index].in_flight_referee.is_some()
                        || self.can_trigger_referee(index)
                    {
                        if self.agents[index].in_flight_referee.is_none() {
                            self.spawn_referee_check(index, RefereeTrigger::ExitZero);
                        }
                        self.agents[index].life =
                            Life::WaitingRefereeContinue { after: wait_after };
                        return Ok(None);
                    }
                }
                if let Some(after) = wait_after {
                    self.agents[index].life = Life::WaitingContinue { after };
                } else {
                    let text = continue_notice(&self.setup.config, INBOX_CONTINUE_IMMEDIATE);
                    inbox_put_to(&self.agents[index], EXIT_CONTINUE, &text)?;
                    self.agents[index].leg_resumed = true;
                    self.agent_start(index)?;
                }
            }
            EXIT_RESTART => {
                if self.setup.config.relay.is_some() {
                    self.spool_accept()?;
                    if self.spend()? >= self.budget_dollars {
                        let after = wait_seconds
                            .and_then(|delay| now.checked_add(Duration::from_secs(delay)))
                            .unwrap_or(now);
                        self.agents[index].life = Life::WaitingRestart { after };
                        return Ok(None);
                    }
                    if let Some(hard_reason) = self.pending_hard_leg_cap_reason(index)? {
                        self.reset_agent_leg(index, hard_reason)?;
                        return Ok(None);
                    }
                    self.leg_cap_warn(index)?;
                }
                if let Some(delay) = wait_seconds {
                    let after = now
                        .checked_add(Duration::from_secs(delay))
                        .unwrap_or(self.deadline);
                    self.agents[index].life = Life::WaitingRestart { after };
                } else {
                    self.agent_start(index)?;
                }
            }
            EXIT_FINISHED => {
                self.agents[index].life = Life::Finished;
            }
            EXIT_ENDED | EXIT_REJECTED => {}
            _ => unreachable!("every exit outcome is handled"),
        }
        Ok(None)
    }

    fn handle_usage_limit(
        &mut self,
        index: usize,
        output_last_line: Option<String>,
    ) -> Result<Option<Reason>, String> {
        let trigger_number = self.agents[index].number;
        let trigger_credential = self.agents[index].credential.clone();
        self.agents[index].in_flight_referee = None;
        let previous = std::mem::replace(&mut self.agents[index].life, Life::UsageLimited);
        self.agents[index].continue_streak = 0;
        self.agents[index].unhealthy_streak = 0;
        if let Life::Running(running) = previous {
            stop_running_agent(self.setup.memory.as_ref(), trigger_number, running)?;
            self.agent_journal_read(index)?;
            self.agents[index].journal.clear_last_end();
        }
        let has_healthy_other_credential =
            self.agents.iter().enumerate().any(|(other_index, other)| {
                other_index != index
                    && other.is_active()
                    && !shares_credential(trigger_credential.as_ref(), other.credential.as_ref())
            });
        if !has_healthy_other_credential {
            return Ok(Some(Reason::UsageLimit {
                agent: trigger_number,
                output_last_line,
            }));
        }
        self.journal.event(json!({
            "event": EVENT_AGENT_QUIESCED,
            "agent": trigger_number,
            "reason": EXIT_USAGE_LIMIT,
            "triggered_by": trigger_number,
        }))?;
        let sibling_indices: Vec<usize> = self
            .agents
            .iter()
            .enumerate()
            .filter_map(|(other_index, other)| {
                (other_index != index
                    && other.is_active()
                    && shares_credential(trigger_credential.as_ref(), other.credential.as_ref()))
                .then_some(other_index)
            })
            .collect();
        for sibling_index in sibling_indices {
            self.quiesce_sibling(sibling_index, trigger_number)?;
        }
        assert!(
            self.agents.iter().any(Agent::is_active),
            "partial usage_limit quiesce leaves at least one active agent on another credential"
        );
        Ok(None)
    }

    fn quiesce_sibling(&mut self, index: usize, triggered_by: u32) -> Result<(), String> {
        let number = self.agents[index].number;
        assert!(
            self.agents[index].is_active(),
            "only active siblings are quiesced"
        );
        self.agents[index].in_flight_referee = None;
        let previous = std::mem::replace(&mut self.agents[index].life, Life::UsageLimited);
        self.agents[index].continue_streak = 0;
        self.agents[index].unhealthy_streak = 0;
        if let Life::Running(running) = previous {
            stop_running_agent(self.setup.memory.as_ref(), number, running)?;
            self.agent_journal_read(index)?;
            self.agents[index].journal.clear_last_end();
        }
        self.journal.event(json!({
            "event": EVENT_AGENT_QUIESCED,
            "agent": number,
            "reason": EXIT_USAGE_LIMIT,
            "triggered_by": triggered_by,
        }))
    }

    fn agents_poll(&mut self) -> Result<Option<Reason>, String> {
        let now = Instant::now();
        let left = self.deadline.saturating_duration_since(now);
        for index in 0..self.agents.len() {
            let number = self.agents[index].number;
            let prep_done = matches!(
                &self.agents[index].life,
                Life::PreparingLeg { handle, .. } if handle.is_finished()
            );
            if prep_done {
                let Life::PreparingLeg {
                    leg,
                    direction,
                    handle,
                } = std::mem::replace(&mut self.agents[index].life, Life::Ended)
                else {
                    unreachable!("matched finished PreparingLeg");
                };
                let outcome = handle.join().map_err(|_| {
                    format!("stretch target worker thread panicked for agent {number}")
                })?;
                match outcome {
                    Ok(stretch) => {
                        let call_dollars = self.record_referee_tokens(number, stretch.usage)?;
                        self.journal.event(json!({
                            "event": EVENT_STRETCH_TARGET,
                            "agent": number,
                            "leg": leg,
                            "tier": stretch.tier.as_str(),
                            "current_record": stretch.current_record,
                            "stretch_target": stretch.target,
                            "fallback": stretch.fallback,
                            "input_tokens": stretch.usage.input_tokens,
                            "cached_input_tokens": stretch.usage.cached_input_tokens,
                            "output_tokens": stretch.usage.output_tokens,
                            "referee_spend_dollars": call_dollars,
                        }))?;
                        if self.spend()? >= self.budget_dollars {
                            return Ok(Some(Reason::Budget));
                        }
                        if Instant::now() >= self.deadline {
                            return Ok(Some(Reason::Time));
                        }
                        if self.agents[index].current_leg == leg {
                            let op = match direction {
                                Direction::Lower => "<=",
                                Direction::Higher => ">=",
                            };
                            self.agents[index].task_hints.stretch_line = Some(format!(
                                "- Stretch target for this leg: aim for measure {op} {} (current record: {}).",
                                stretch.target, stretch.current_record
                            ));
                            self.setup.session_refresh_with_hints(
                                number,
                                &self.agents[index].task_hints,
                            )?;
                            self.agent_start(index)?;
                        }
                    }
                    Err(RefereeError::UsageLimit(msg)) => {
                        if let Some(reason) = self.handle_usage_limit(index, Some(msg))? {
                            return Ok(Some(reason));
                        }
                    }
                    Err(RefereeError::Transient(msg)) => {
                        return Err(format!("unexpected stretch target error: {msg}"));
                    }
                }
                continue;
            }
            match &mut self.agents[index].life {
                Life::PreparingLeg { .. } | Life::WaitingRefereeContinue { .. } => {}
                Life::Running(running) => {
                    let waited = running
                        .child
                        .try_wait()
                        .map_err(|error| format!("cannot wait for agent {number}: {error}"))?;
                    if let Some(status) = waited
                        && let Some(reason) = self.agent_exited(index, status)?
                    {
                        return Ok(Some(reason));
                    }
                }
                Life::WaitingContinue { after } => {
                    let after = *after;
                    if left < self.setup.config.continue_min() {
                        self.agents[index].life = Life::Finished;
                        self.agents[index].continue_streak = 0;
                        self.journal.event(json!({
                            "event": EVENT_AGENT_FINISHED,
                            "agent": number,
                        }))?;
                    } else if now >= after && now < self.deadline {
                        if let Some(hard_reason) = self.pending_hard_leg_cap_reason(index)? {
                            self.reset_agent_leg(index, hard_reason)?;
                        } else {
                            if self.setup.config.relay.is_some() {
                                self.leg_cap_warn(index)?;
                            }
                            let text = if self.agents[index].continue_streak > 0 {
                                continue_notice_with_prefix(
                                    &self.setup.config,
                                    INBOX_CONTINUES_BACKOFF,
                                )
                            } else {
                                continue_notice(&self.setup.config, INBOX_CONTINUES)
                            };
                            inbox_put_to(&self.agents[index], EXIT_CONTINUE, &text)?;
                            self.agents[index].leg_resumed = true;
                            self.agent_start(index)?;
                        }
                    }
                }
                Life::WaitingRestart { after } => {
                    let after = *after;
                    if now >= after && now < self.deadline {
                        if let Some(hard_reason) = self.pending_hard_leg_cap_reason(index)? {
                            self.reset_agent_leg(index, hard_reason)?;
                        } else {
                            if self.setup.config.relay.is_some() {
                                self.leg_cap_warn(index)?;
                            }
                            self.agent_start(index)?;
                        }
                    }
                }
                Life::Ended | Life::Finished | Life::UsageLimited => {}
            }
        }
        if self.agents.iter().any(Agent::is_active) {
            return Ok(None);
        }
        if self
            .agents
            .iter()
            .any(|agent| matches!(agent.life, Life::Finished))
        {
            return Ok(Some(Reason::AgentsFinished));
        }
        Ok(Some(Reason::AgentsEnded))
    }

    fn spend(&mut self) -> Result<f64, String> {
        let mut dollars = self.referee_spent;
        for index in 0..self.agents.len() {
            self.agent_journal_read(index)?;
            let agent = &self.agents[index];
            let prices = self.setup.effective_prices(agent.number);
            let agent_dollars =
                agent
                    .spend_state
                    .total_dollars(agent.journal.tokens(), prices, agent.number)?;
            dollars = add_finite_dollars(dollars, agent_dollars, "total run spend")?;
        }
        Ok(dollars)
    }

    fn deliver_to_agent_if_leg(
        &mut self,
        agent: u32,
        leg: u64,
        kind: &str,
        text: &str,
    ) -> Result<(), String> {
        if let Some(target) = self
            .agents
            .iter_mut()
            .find(|entry| entry.number == agent && entry.current_leg == leg)
        {
            inbox_deliver(target, kind, text)?;
        }
        Ok(())
    }

    fn preflight_concurrency(&self) -> usize {
        let cpus = std::thread::available_parallelism()
            .map(NonZeroUsize::get)
            .unwrap_or(1);
        cpus.max(self.judge_concurrency as usize)
    }

    fn enqueue_accepted(&mut self, accepted: Accepted) {
        if self.setup.package.judge.preflight.is_some() {
            self.preflight_pending.push_back(accepted);
        } else {
            let number = accepted.number;
            let replaced = self.pending.insert(number, accepted);
            assert!(
                replaced.is_none(),
                "submission {number} queued more than once"
            );
        }
    }

    fn has_earlier_unsettled(&self, number: u64) -> bool {
        self.preflight_pending
            .iter()
            .any(|item| item.number < number)
            || self
                .preflighting
                .iter()
                .any(|item| item.accepted.number < number)
            || self.pending.keys().any(|&queued| queued < number)
            || self
                .judging
                .iter()
                .any(|item| item.accepted.number < number)
    }

    fn pending_blocks_in_flight(&self) -> bool {
        if self.setup.package.judge.recheck.is_none() {
            return false;
        }
        let Some(&earliest_pending) = self.pending.keys().next() else {
            return false;
        };
        let latest_in_flight = self
            .judging
            .iter()
            .map(|item| item.accepted.number)
            .chain(self.ready.keys().copied())
            .chain(self.rechecking.iter().map(|active| active.number))
            .max();
        latest_in_flight.is_some_and(|latest| earliest_pending < latest)
    }

    fn unstarted_queued_count(&self, agent: u32, leg: u64) -> usize {
        self.preflight_pending
            .iter()
            .filter(|item| item.agent == agent && item.leg == leg)
            .count()
            + self
                .pending
                .values()
                .filter(|item| item.agent == agent && item.leg == leg)
                .count()
    }

    fn oldest_unstarted_queued_leg_number(&self, agent: u32, leg: u64) -> Option<u64> {
        self.preflight_pending
            .iter()
            .chain(self.pending.values())
            .filter(|item| item.agent == agent && item.leg == leg)
            .min_by_key(|item| item.number)
            .map(|item| item.leg_number)
    }

    fn try_retract(
        &mut self,
        agent: u32,
        current_leg: u64,
        target_leg_number: u64,
        replaced_by: Option<(u64, u64)>,
    ) -> Result<RetractOutcome, String> {
        if target_leg_number == 0 {
            return Ok(RetractOutcome::Rejected {
                leg_number: 0,
                reason: RetractFailure::InvalidNumber,
            });
        }
        if replaced_by.is_some_and(|(_, rep_leg_num)| rep_leg_num == target_leg_number) {
            return Ok(RetractOutcome::Rejected {
                leg_number: target_leg_number,
                reason: RetractFailure::CannotReplaceSelf,
            });
        }
        let matches_leg = |item_agent: u32, item_leg: u64, item_leg_number: u64| {
            item_agent == agent && item_leg == current_leg && item_leg_number == target_leg_number
        };
        let removed_queued = if let Some(position) = self
            .preflight_pending
            .iter()
            .position(|item| matches_leg(item.agent, item.leg, item.leg_number))
        {
            let Some(accepted) = self.preflight_pending.remove(position) else {
                unreachable!("preflight-pending submission at found position exists");
            };
            Some(accepted)
        } else if let Some(&global_key) = self.pending.iter().find_map(|(key, item)| {
            matches_leg(item.agent, item.leg, item.leg_number).then_some(key)
        }) {
            let Some(accepted) = self.pending.remove(&global_key) else {
                unreachable!("pending submission at found key exists");
            };
            Some(accepted)
        } else {
            None
        };
        if let Some(accepted) = removed_queued {
            let target_global = accepted.number;
            assert_eq!(accepted.agent, agent);
            assert_eq!(accepted.leg, current_leg);
            assert_eq!(accepted.leg_number, target_leg_number);
            assert!(
                !results::path(&self.setup.run, Some(agent), target_global).exists(),
                "retracted submission {target_global} has no prior result file"
            );
            assert!(
                self.results
                    .iter()
                    .all(|result| result.number != target_global),
                "retracted submission {target_global} is not already in results"
            );
            assert!(
                self.preflight_pending
                    .iter()
                    .all(|item| item.number != target_global),
                "retracted submission {target_global} is not in preflight_pending"
            );
            assert!(
                self.preflighting
                    .iter()
                    .all(|item| item.accepted.number != target_global),
                "retracted submission {target_global} is not in preflighting"
            );
            assert!(
                !self.pending.contains_key(&target_global),
                "retracted submission {target_global} is not in pending"
            );
            assert!(
                self.judging
                    .iter()
                    .all(|item| item.accepted.number != target_global),
                "retracted submission {target_global} is not in judging"
            );
            assert!(
                !self.ready.contains_key(&target_global),
                "retracted submission {target_global} is not in ready"
            );
            assert!(
                self.rechecking
                    .as_ref()
                    .is_none_or(|active| active.number != target_global),
                "retracted submission {target_global} is not in rechecking"
            );
            let replaced_by_global = replaced_by.map(|(global, _)| global);
            let notes = match replaced_by {
                Some((_, replacement_leg)) => format!(
                    "retracted by author before judging; replaced by submission {replacement_leg}"
                ),
                None => "retracted by author before judging".to_owned(),
            };
            let files = accepted.files.unwrap_or_default();
            let at = since_epoch().as_secs();
            let judged = Judged {
                number: target_global,
                agent: Some(agent),
                leg: Some(current_leg),
                leg_number: Some(target_leg_number),
                at,
                files,
                verdict: Verdict::Retracted {
                    replaced_by: replaced_by_global,
                    notes,
                },
            };
            judged.write(&self.setup.run)?;
            let mut event = json!({
                "event": EVENT_RETRACTED,
                "number": target_global,
                "agent": agent,
                "leg": current_leg,
                "leg_number": target_leg_number,
            });
            if let Some(replacement_global) = replaced_by_global {
                event["replaced_by"] = json!(replacement_global);
            }
            self.journal.event_at(event, at)?;
            self.results.push(judged);
            return Ok(RetractOutcome::Retracted {
                leg_number: target_leg_number,
            });
        }
        if self.preflighting.iter().any(|item| {
            matches_leg(
                item.accepted.agent,
                item.accepted.leg,
                item.accepted.leg_number,
            )
        }) {
            return Ok(RetractOutcome::Rejected {
                leg_number: target_leg_number,
                reason: RetractFailure::AlreadyPreflighting,
            });
        }
        if self.judging.iter().any(|item| {
            matches_leg(
                item.accepted.agent,
                item.accepted.leg,
                item.accepted.leg_number,
            )
        }) || self
            .ready
            .values()
            .any(|item| matches_leg(item.agent, item.leg, item.leg_number))
            || self
                .rechecking
                .as_ref()
                .is_some_and(|active| matches_leg(active.agent, active.leg, active.leg_number))
            || self
                .usage_limited
                .iter()
                .any(|&(_, owner, leg, leg_num)| matches_leg(owner, leg, leg_num))
        {
            return Ok(RetractOutcome::Rejected {
                leg_number: target_leg_number,
                reason: RetractFailure::AlreadyJudging,
            });
        }
        if let Some(result) = self.results.iter().find(|result| {
            result.agent == Some(agent)
                && result.leg == Some(current_leg)
                && result.leg_number == Some(target_leg_number)
        }) {
            let reason = if result.is_retracted() {
                RetractFailure::AlreadyRetracted
            } else {
                RetractFailure::AlreadySettled {
                    verdict: result.verdict.label(),
                }
            };
            return Ok(RetractOutcome::Rejected {
                leg_number: target_leg_number,
                reason,
            });
        }
        Ok(RetractOutcome::Rejected {
            leg_number: target_leg_number,
            reason: RetractFailure::NotFound,
        })
    }

    fn apply_standalone_retract(
        &mut self,
        agent: u32,
        current_leg: u64,
        target_leg_number: u64,
    ) -> Result<Result<String, String>, String> {
        match self.try_retract(agent, current_leg, target_leg_number, None)? {
            RetractOutcome::Retracted { leg_number } => {
                self.deliver_to_agent_if_leg(
                    agent,
                    current_leg,
                    &format!("retract-{leg_number}"),
                    &format!("Submission {leg_number} was retracted before judging.\n"),
                )?;
                Ok(Ok(format!("submission {leg_number} retracted")))
            }
            RetractOutcome::Rejected { leg_number, reason } => {
                let detail = reason.detail();
                self.deliver_to_agent_if_leg(
                    agent,
                    current_leg,
                    &format!("retract-{leg_number}"),
                    &format!("Cannot retract submission {leg_number}: {detail}.\n"),
                )?;
                Ok(Err(format!(
                    "cannot retract submission {leg_number}: {detail}"
                )))
            }
        }
    }

    fn apply_replaces(
        &mut self,
        agent: u32,
        current_leg: u64,
        replacement_global: u64,
        replacement_leg: u64,
        targets: &[u64],
    ) -> Result<Vec<String>, String> {
        let mut notes = Vec::new();
        for &target_leg in targets {
            match self.try_retract(
                agent,
                current_leg,
                target_leg,
                Some((replacement_global, replacement_leg)),
            )? {
                RetractOutcome::Retracted { leg_number } => {
                    self.deliver_to_agent_if_leg(
                        agent,
                        current_leg,
                        &format!("retract-{leg_number}"),
                        &format!(
                            "Submission {leg_number} was retracted before judging (replaced by submission {replacement_leg}).\n"
                        ),
                    )?;
                }
                RetractOutcome::Rejected { leg_number, reason } => {
                    let detail = reason.detail();
                    notes.push(format!(
                        "submission {leg_number} was not retracted: {detail}"
                    ));
                    self.deliver_to_agent_if_leg(
                        agent,
                        current_leg,
                        &format!("retract-{leg_number}"),
                        &format!(
                            "Submission {replacement_leg} was queued, but submission {leg_number} was not retracted: {detail}.\n"
                        ),
                    )?;
                }
            }
        }
        Ok(notes)
    }

    fn spool_accept(&mut self) -> Result<(), String> {
        let forbid_record_json = matches!(
            self.setup.package.judge.objective,
            Objective::SingleDirection { .. }
        );
        for spooled in spool::scan(&self.setup.run, self.setup.config.agents)? {
            let Some(staged_spool) = spool::stage_spooled(&self.setup.run, &spooled)? else {
                continue;
            };
            let agent_index = staged_spool.agent as usize - 1;
            let current_leg = self.agents[agent_index].current_leg;
            match staged_spool.kind {
                SpooledKind::RawSubmit => {
                    let (Some(number), Some(leg_number)) = (
                        self.submissions.checked_add(1),
                        self.agents[agent_index].leg_submissions.checked_add(1),
                    ) else {
                        spool::cleanup_staged(&self.setup.run, &staged_spool);
                        return Err("submission counter reached maximum value".to_owned());
                    };
                    let accepted = spool::accept(
                        &self.setup.run,
                        &staged_spool,
                        number,
                        current_leg,
                        leg_number,
                        forbid_record_json,
                    )?;
                    self.submissions = number;
                    self.agents[agent_index].leg_submissions = leg_number;
                    self.journal.event(json!({
                        "event": EVENT_SUBMISSION,
                        "number": accepted.number,
                        "agent": accepted.agent,
                        "leg": accepted.leg,
                        "leg_number": accepted.leg_number,
                    }))?;
                    if accepted.files.is_ok() {
                        while self.unstarted_queued_count(staged_spool.agent, current_leg)
                            >= self.setup.config.max_pending_per_agent
                        {
                            let Some(oldest_leg_number) = self.oldest_unstarted_queued_leg_number(
                                staged_spool.agent,
                                current_leg,
                            ) else {
                                unreachable!(
                                    "unstarted queued count is at least max_pending_per_agent >= 1"
                                );
                            };
                            let outcome = self.try_retract(
                                staged_spool.agent,
                                current_leg,
                                oldest_leg_number,
                                Some((number, leg_number)),
                            )?;
                            let RetractOutcome::Retracted {
                                leg_number: retracted_leg,
                            } = outcome
                            else {
                                unreachable!("oldest unstarted queued submission is retractable");
                            };
                            self.deliver_to_agent_if_leg(
                                staged_spool.agent,
                                current_leg,
                                &format!("retract-{retracted_leg}"),
                                &format!(
                                    "Submission {retracted_leg} was retracted before judging (replaced by submission {leg_number}).\n"
                                ),
                            )?;
                        }
                    }
                    self.enqueue_accepted(accepted);
                }
                SpooledKind::ReplaceSubmit => {
                    let staged = match spool::read_replace(
                        &self.setup.run,
                        &staged_spool,
                        forbid_record_json,
                    ) {
                        Ok(staged) => staged,
                        Err(StageError::Rejected(error)) => {
                            spool::finish_staged(
                                &self.setup.run,
                                &staged_spool,
                                &SpoolReply::Error { error },
                            )?;
                            continue;
                        }
                        Err(StageError::Fatal(error)) => {
                            spool::cleanup_staged(&self.setup.run, &staged_spool);
                            return Err(error);
                        }
                    };
                    let (Some(number), Some(leg_number)) = (
                        self.submissions.checked_add(1),
                        self.agents[agent_index].leg_submissions.checked_add(1),
                    ) else {
                        drop(staged);
                        spool::finish_staged(
                            &self.setup.run,
                            &staged_spool,
                            &SpoolReply::Error {
                                error: "submission counter reached maximum value".to_owned(),
                            },
                        )?;
                        continue;
                    };
                    let names =
                        match staged
                            .staged
                            .publish(&self.setup.run, staged_spool.agent, number)
                        {
                            Ok(names) => names,
                            Err(error) => {
                                spool::cleanup_staged(&self.setup.run, &staged_spool);
                                return Err(error);
                            }
                        };
                    self.submissions = number;
                    self.agents[agent_index].leg_submissions = leg_number;
                    if let Err(error) = self.journal.event(json!({
                        "event": EVENT_SUBMISSION,
                        "number": number,
                        "agent": staged_spool.agent,
                        "leg": current_leg,
                        "leg_number": leg_number,
                        "replaces": staged.replaces,
                    })) {
                        spool::cleanup_staged(&self.setup.run, &staged_spool);
                        return Err(error);
                    }
                    self.enqueue_accepted(Accepted {
                        number,
                        agent: staged_spool.agent,
                        leg: current_leg,
                        leg_number,
                        files: Ok(names),
                    });
                    let notes = match self.apply_replaces(
                        staged_spool.agent,
                        current_leg,
                        number,
                        leg_number,
                        &staged.replaces,
                    ) {
                        Ok(notes) => notes,
                        Err(error) => {
                            spool::cleanup_staged(&self.setup.run, &staged_spool);
                            return Err(error);
                        }
                    };
                    spool::finish_staged(
                        &self.setup.run,
                        &staged_spool,
                        &SpoolReply::Submitted {
                            number: leg_number,
                            notes,
                        },
                    )?;
                }
                SpooledKind::Retract => {
                    let submission = match spool::read_retract(&staged_spool) {
                        Ok(submission) => submission,
                        Err(error) => {
                            spool::finish_staged(
                                &self.setup.run,
                                &staged_spool,
                                &SpoolReply::Error { error },
                            )?;
                            continue;
                        }
                    };
                    let reply = match self.apply_standalone_retract(
                        staged_spool.agent,
                        current_leg,
                        submission,
                    ) {
                        Ok(Ok(message)) => SpoolReply::Retracted { message },
                        Ok(Err(error)) => SpoolReply::Error { error },
                        Err(error) => {
                            spool::cleanup_staged(&self.setup.run, &staged_spool);
                            return Err(error);
                        }
                    };
                    spool::finish_staged(&self.setup.run, &staged_spool, &reply)?;
                }
                SpooledKind::Results => {
                    let reply = match spool::read_results(&staged_spool) {
                        Ok(()) => {
                            let output = spool::format_leg_results(
                                &self.results,
                                staged_spool.agent,
                                current_leg,
                                &self.setup.package.judge.objective,
                                self.setup.config.isolated,
                            );
                            SpoolReply::Results { output }
                        }
                        Err(error) => SpoolReply::Error { error },
                    };
                    spool::finish_staged(&self.setup.run, &staged_spool, &reply)?;
                }
            }
        }
        Ok(())
    }

    fn commit_delta(&self, snapshot_version: u64, current_version: u64) -> CommitDelta {
        assert!(
            current_version > snapshot_version && current_version == self.commit_version,
            "commit delta requires a strictly newer current_version"
        );
        let committed: Vec<Value> = self
            .results
            .iter()
            .filter(|result| {
                self.result_commit_versions
                    .get(&result.number)
                    .is_some_and(|&version| version > snapshot_version)
            })
            .map(Judged::to_json_value)
            .collect();
        assert!(
            !committed.is_empty(),
            "dirty snapshot delta has at least one committed result"
        );
        let withdrawn: Vec<WithdrawnDelta> = self
            .withdrawal_commit_versions
            .iter()
            .filter(|entry| entry.commit_version > snapshot_version)
            .map(|entry| WithdrawnDelta {
                number: entry.number,
                withdrawn_by: entry.withdrawn_by,
            })
            .collect();
        CommitDelta {
            snapshot_version,
            current_version,
            committed,
            withdrawn,
        }
    }

    fn drain_ready(&mut self) -> Result<(), String> {
        assert!(
            self.setup.package.judge.recheck.is_some(),
            "drain_ready only runs when recheck is configured"
        );
        while self.rechecking.is_none() {
            let Some(&head_number) = self.ready.keys().next() else {
                break;
            };
            if self.has_earlier_unsettled(head_number) {
                break;
            }
            assert!(
                self.preflight_pending
                    .iter()
                    .all(|item| item.number > head_number),
                "submission {head_number} cannot be in both ready and preflight_pending"
            );
            assert!(
                self.preflighting
                    .iter()
                    .all(|item| item.accepted.number > head_number),
                "submission {head_number} cannot be in both ready and preflighting"
            );
            assert!(
                self.pending.keys().all(|&number| number > head_number),
                "submission {head_number} cannot be in both ready and pending"
            );
            assert!(
                self.judging
                    .iter()
                    .all(|item| item.accepted.number > head_number),
                "submission {head_number} cannot be in both ready and judging"
            );
            let Some(entry) = self.ready.remove(&head_number) else {
                unreachable!("head entry exists in ready");
            };
            assert_eq!(entry.number, head_number);
            match entry.verdict {
                ReadyVerdict::Final { files, judgment } => {
                    assert!(
                        !judgment.allows_recheck(),
                        "final ready verdict cannot require recheck"
                    );
                    let judgment = settled(
                        &self.results,
                        entry.number,
                        Some((entry.agent, entry.leg)),
                        self.setup.config.isolated,
                        judgment,
                    );
                    self.result_add(
                        entry.number,
                        Some((entry.agent, entry.leg, entry.leg_number)),
                        files,
                        judgment,
                    )?;
                }
                ReadyVerdict::Recheckable {
                    files,
                    judgment,
                    scratch,
                    snapshot_version,
                } => {
                    assert!(
                        self.commit_version >= snapshot_version,
                        "commit_version is monotonic"
                    );
                    if self.commit_version == snapshot_version {
                        scratch.cleanup()?;
                        let judgment = settled(
                            &self.results,
                            entry.number,
                            Some((entry.agent, entry.leg)),
                            self.setup.config.isolated,
                            judgment,
                        );
                        self.result_add(
                            entry.number,
                            Some((entry.agent, entry.leg, entry.leg_number)),
                            files,
                            judgment,
                        )?;
                    } else {
                        let current_version = self.commit_version;
                        let delta = self.commit_delta(snapshot_version, current_version);
                        let runtime = self.setup.judge_runtime();
                        let mut rechecking = Rechecking::start(
                            &self.setup.run,
                            &self.setup.package,
                            entry.number,
                            &files_directory(&self.setup.run, Some(entry.agent), entry.number),
                            &files,
                            scratch,
                            &judgment,
                            &delta,
                            &runtime,
                        )?;
                        if let Err(error) = self.journal.event(json!({
                            "event": EVENT_RECHECK,
                            "number": entry.number,
                            "snapshot_version": snapshot_version,
                            "current_version": current_version,
                        })) {
                            let _ = rechecking.kill(&runtime);
                            return Err(error);
                        }
                        self.rechecking = Some(ActiveRecheck {
                            number: entry.number,
                            agent: entry.agent,
                            leg: entry.leg,
                            leg_number: entry.leg_number,
                            files,
                            current_version,
                            command_spend_dollars: judgment.spend_dollars,
                            rechecking,
                        });
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn settle_preflight_failure(
        &mut self,
        accepted: Accepted,
        judgment: Judgment,
    ) -> Result<(), String> {
        let number = accepted.number;
        let agent = accepted.agent;
        assert!(
            judgment.withdraws.is_empty() && judgment.spend_dollars.is_none(),
            "preflight failure never carries withdrawals or judge spend"
        );
        assert!(
            matches!(
                judgment.verdict,
                Verdict::Invalid {
                    failure_reason: FailureReason::Preflight | FailureReason::JudgeTimeout,
                    ..
                }
            ),
            "preflight failure verdict must be preflight or judge_timeout"
        );
        assert!(
            !results::path(&self.setup.run, Some(agent), number).exists(),
            "result {number} is settled once"
        );
        assert!(
            self.results.iter().all(|result| result.number != number),
            "result {number} is not already in results"
        );
        assert!(
            self.rechecking
                .as_ref()
                .is_none_or(|active| active.number < number),
            "preflight failure during active recheck must belong to a later submission"
        );
        let files = accepted.files.unwrap_or_default();
        let leg = accepted.leg;
        let leg_number = accepted.leg_number;
        let at = since_epoch().as_secs();
        let judged = Judged {
            number,
            agent: Some(agent),
            leg: Some(leg),
            leg_number: Some(leg_number),
            at,
            files,
            verdict: judgment.verdict,
        };
        judged.write(&self.setup.run)?;
        let mut event = judged.to_json_value();
        event["event"] = json!(EVENT_RESULT);
        self.journal.event_at(event, at)?;
        let text = match &judged.verdict {
            Verdict::Invalid {
                failure_reason,
                notes,
            } => {
                let Ok(notes_json) = serde_json::to_string(notes) else {
                    unreachable!("a string serializes");
                };
                format!(
                    "Submission {leg_number} is invalid ({}). Notes: {notes_json}\n",
                    failure_reason.as_str()
                )
            }
            Verdict::Valid { .. } | Verdict::Withdrawn { .. } | Verdict::Retracted { .. } => {
                unreachable!("validated preflight failure is invalid");
            }
        };
        self.results.push(judged);
        self.deliver_to_agent_if_leg(agent, leg, &format!("result-{leg_number}"), &text)
    }

    fn settle_unreadable_submission(
        &mut self,
        accepted: Accepted,
        error: String,
        recheck_enabled: bool,
    ) -> Result<(), String> {
        let notes = format!(
            "the submission was not judged: {error}; send regular files with `{SUBMIT_COMMAND} <file>...`"
        );
        let judgment = Judgment {
            verdict: Verdict::Invalid {
                failure_reason: FailureReason::InvalidSubmission,
                notes,
            },
            withdraws: Vec::new(),
            spend_dollars: None,
        };
        if recheck_enabled {
            let replaced = self.ready.insert(
                accepted.number,
                ReadySubmission {
                    number: accepted.number,
                    agent: accepted.agent,
                    leg: accepted.leg,
                    leg_number: accepted.leg_number,
                    verdict: ReadyVerdict::Final {
                        files: Vec::new(),
                        judgment,
                    },
                },
            );
            assert!(
                replaced.is_none(),
                "submission {} entered ready buffer more than once",
                accepted.number
            );
            self.drain_ready()
        } else {
            self.result_add(
                accepted.number,
                Some((accepted.agent, accepted.leg, accepted.leg_number)),
                Vec::new(),
                judgment,
            )
        }
    }

    fn judge_step(&mut self, mut dispatch: DispatchBudget<'_>) -> Result<Option<Reason>, String> {
        let preflight_enabled = self.setup.package.judge.preflight.is_some();
        let recheck_enabled = self.setup.package.judge.recheck.is_some();
        let mut limit: Option<(u64, Option<String>)> = None;
        if let Some(mut active) = self.rechecking.take() {
            assert!(
                recheck_enabled,
                "rechecking only runs when recheck is configured"
            );
            assert!(
                self.preflight_pending
                    .iter()
                    .all(|item| active.number < item.number),
                "active recheck is strictly earlier than all preflight-pending submissions"
            );
            assert!(
                self.preflighting
                    .iter()
                    .all(|item| active.number < item.accepted.number),
                "active recheck is strictly earlier than all in-flight preflights"
            );
            assert!(
                self.pending.keys().all(|&number| active.number < number),
                "active recheck is strictly earlier than all pending submissions"
            );
            assert!(
                self.judging
                    .iter()
                    .all(|item| active.number < item.accepted.number),
                "active recheck is strictly earlier than all in-flight judging"
            );
            assert!(
                self.ready.keys().all(|&number| active.number < number),
                "active recheck is strictly earlier than all ready submissions"
            );
            let runtime = self.setup.judge_runtime();
            match active.rechecking.poll(&runtime)? {
                Some(Outcome::Judged(final_judgment)) => {
                    assert_eq!(
                        self.commit_version, active.current_version,
                        "no commit occurred during serial recheck"
                    );
                    let final_judgment =
                        combine_recheck_spend(active.command_spend_dollars, final_judgment);
                    let final_judgment = settled(
                        &self.results,
                        active.number,
                        Some((active.agent, active.leg)),
                        self.setup.config.isolated,
                        final_judgment,
                    );
                    self.result_add(
                        active.number,
                        Some((active.agent, active.leg, active.leg_number)),
                        active.files,
                        final_judgment,
                    )?;
                }
                Some(Outcome::UsageLimit(output_last_line)) => {
                    self.usage_limited.push((
                        active.number,
                        active.agent,
                        active.leg,
                        active.leg_number,
                    ));
                    select_usage_limit(&mut limit, active.number, output_last_line);
                }
                None => {
                    self.rechecking = Some(active);
                }
            }
        }
        let judging = std::mem::take(&mut self.judging);
        let mut finished = Vec::new();
        let runtime = self.setup.judge_runtime();
        for mut item in judging {
            match item.judging.poll(&runtime)? {
                Some(JudgingOutcome::Judged {
                    judgment,
                    recheck_scratch,
                }) => finished.push((
                    item.accepted,
                    item.snapshot_version,
                    judgment,
                    recheck_scratch,
                )),
                Some(JudgingOutcome::UsageLimit(output_last_line)) => {
                    self.usage_limited.push((
                        item.accepted.number,
                        item.accepted.agent,
                        item.accepted.leg,
                        item.accepted.leg_number,
                    ));
                    select_usage_limit(&mut limit, item.accepted.number, output_last_line);
                }
                None => self.judging.push(item),
            }
        }
        if recheck_enabled {
            for (accepted, snapshot_version, judgment, recheck_scratch) in finished {
                let Ok(files) = accepted.files else {
                    unreachable!("only a submission with files is judged");
                };
                let verdict = match recheck_scratch {
                    Some(scratch) => {
                        assert!(
                            judgment.allows_recheck(),
                            "recheck scratch is kept only for recheckable judgments"
                        );
                        ReadyVerdict::Recheckable {
                            files,
                            judgment,
                            scratch,
                            snapshot_version,
                        }
                    }
                    None => {
                        assert!(
                            !judgment.allows_recheck(),
                            "recheckable judgment with recheck configured keeps its scratch"
                        );
                        ReadyVerdict::Final { files, judgment }
                    }
                };
                let replaced = self.ready.insert(
                    accepted.number,
                    ReadySubmission {
                        number: accepted.number,
                        agent: accepted.agent,
                        leg: accepted.leg,
                        leg_number: accepted.leg_number,
                        verdict,
                    },
                );
                assert!(
                    replaced.is_none(),
                    "submission {} entered ready buffer more than once",
                    accepted.number
                );
            }
            if let Some((submission, output_last_line)) = limit {
                return Ok(Some(Reason::JudgeUsageLimit {
                    submission,
                    output_last_line,
                }));
            }
        } else {
            assert!(self.ready.is_empty(), "ready buffer unused without recheck");
            assert!(
                self.rechecking.is_none(),
                "rechecking unused without recheck"
            );
            finished.sort_by_key(|(accepted, _, _, _)| accepted.number);
            for (accepted, _, judgment, recheck_scratch) in finished {
                assert!(
                    recheck_scratch.is_none(),
                    "recheck scratch is never kept without recheck"
                );
                let Ok(files) = accepted.files else {
                    unreachable!("only a submission with files is judged");
                };
                let judgment = settled(
                    &self.results,
                    accepted.number,
                    Some((accepted.agent, accepted.leg)),
                    self.setup.config.isolated,
                    judgment,
                );
                self.result_add(
                    accepted.number,
                    Some((accepted.agent, accepted.leg, accepted.leg_number)),
                    files,
                    judgment,
                )?;
            }
            if let Some((submission, output_last_line)) = limit {
                return Ok(Some(Reason::JudgeUsageLimit {
                    submission,
                    output_last_line,
                }));
            }
        }
        if preflight_enabled {
            let preflighting = std::mem::take(&mut self.preflighting);
            let mut rejected = Vec::new();
            let runtime = self.setup.judge_runtime();
            for mut item in preflighting {
                match item.preflighting.poll(&runtime)? {
                    Some(PreflightOutcome::Passed) => {
                        let number = item.accepted.number;
                        let replaced = self.pending.insert(number, item.accepted);
                        assert!(
                            replaced.is_none(),
                            "submission {number} entered judge queue more than once"
                        );
                    }
                    Some(PreflightOutcome::Rejected(judgment)) => {
                        rejected.push((item.accepted, judgment));
                    }
                    None => self.preflighting.push(item),
                }
            }
            rejected.sort_by_key(|(accepted, _)| accepted.number);
            for (accepted, judgment) in rejected {
                self.settle_preflight_failure(accepted, judgment)?;
            }
            let preflight_limit = self.preflight_concurrency();
            while self.preflighting.len() < preflight_limit {
                match &mut dispatch {
                    DispatchBudget::Unlimited => {}
                    DispatchBudget::Capped(remaining) => {
                        if **remaining == 0 {
                            break;
                        }
                    }
                    DispatchBudget::Paused => break,
                }
                let Some(accepted) = self.preflight_pending.pop_front() else {
                    break;
                };
                if let DispatchBudget::Capped(remaining) = &mut dispatch {
                    **remaining -= 1;
                }
                match accepted.files {
                    Ok(files) => {
                        let runtime = self.setup.judge_runtime();
                        let preflighting = Preflighting::start(
                            &self.setup.run,
                            &self.setup.package,
                            accepted.number,
                            &files_directory(
                                &self.setup.run,
                                Some(accepted.agent),
                                accepted.number,
                            ),
                            &files,
                            &runtime,
                        )?;
                        self.preflighting.push(InFlightPreflight {
                            accepted: Accepted {
                                number: accepted.number,
                                agent: accepted.agent,
                                leg: accepted.leg,
                                leg_number: accepted.leg_number,
                                files: Ok(files),
                            },
                            preflighting,
                        });
                    }
                    Err(error) => {
                        self.settle_unreadable_submission(
                            Accepted {
                                number: accepted.number,
                                agent: accepted.agent,
                                leg: accepted.leg,
                                leg_number: accepted.leg_number,
                                files: Err(error.clone()),
                            },
                            error,
                            recheck_enabled,
                        )?;
                    }
                }
            }
        } else {
            assert!(
                self.preflight_pending.is_empty() && self.preflighting.is_empty(),
                "preflight queues unused without preflight"
            );
        }
        if recheck_enabled {
            self.drain_ready()?;
        }
        assert!(
            self.judge_concurrency > 0,
            "supervisor judge_concurrency is at least one"
        );
        while self.judging.len() < self.judge_concurrency as usize {
            if preflight_enabled {
                if matches!(dispatch, DispatchBudget::Paused) && !self.pending_blocks_in_flight() {
                    break;
                }
            } else {
                match &mut dispatch {
                    DispatchBudget::Unlimited => {}
                    DispatchBudget::Capped(remaining) => {
                        if **remaining == 0 {
                            break;
                        }
                    }
                    DispatchBudget::Paused => break,
                }
            }
            let Some((_, accepted)) = self.pending.pop_first() else {
                break;
            };
            if !preflight_enabled && let DispatchBudget::Capped(remaining) = &mut dispatch {
                **remaining -= 1;
            }
            match accepted.files {
                Ok(files) => {
                    let runtime = self.setup.judge_runtime();
                    let snapshot_version = self.commit_version;
                    let judging = Judging::start(
                        &self.setup.run,
                        &self.setup.package,
                        accepted.number,
                        &files_directory(&self.setup.run, Some(accepted.agent), accepted.number),
                        &files,
                        recheck_enabled,
                        &runtime,
                    )?;
                    self.judging.push(InFlightJudging {
                        accepted: Accepted {
                            number: accepted.number,
                            agent: accepted.agent,
                            leg: accepted.leg,
                            leg_number: accepted.leg_number,
                            files: Ok(files),
                        },
                        judging,
                        snapshot_version,
                    });
                }
                Err(error) => {
                    self.settle_unreadable_submission(
                        Accepted {
                            number: accepted.number,
                            agent: accepted.agent,
                            leg: accepted.leg,
                            leg_number: accepted.leg_number,
                            files: Err(error.clone()),
                        },
                        error,
                        recheck_enabled,
                    )?;
                }
            }
        }
        Ok(None)
    }

    fn result_add(
        &mut self,
        number: u64,
        author: Option<(u32, u64, u64)>,
        files: Vec<String>,
        judgment: Judgment,
    ) -> Result<(), String> {
        let (agent, leg, leg_number) = match author {
            Some((agent, leg, leg_number)) => (Some(agent), Some(leg), Some(leg_number)),
            None => (None, None, None),
        };
        let judged = Judged {
            number,
            agent,
            leg,
            leg_number,
            at: since_epoch().as_secs(),
            files,
            verdict: judgment.verdict,
        };
        assert!(
            self.rechecking.is_none(),
            "no result commits while a serial recheck is running"
        );
        assert!(
            !results::path(&self.setup.run, agent, number).exists(),
            "result {number} is judged once"
        );
        assert!(
            judgment.withdraws.is_empty()
                || matches!(
                    judged.verdict,
                    Verdict::Valid { .. }
                        | Verdict::Invalid {
                            failure_reason: FailureReason::Scientific,
                            ..
                        }
                ),
            "only valid or scientific-invalid judgments may withdraw earlier results"
        );
        let mut withdrawn_events = Vec::new();
        let mut withdrawn_owners = Vec::new();
        for withdrawn in judgment.withdraws {
            let Some(result) = self
                .results
                .iter_mut()
                .find(|result| result.number == withdrawn)
            else {
                unreachable!("a withdrawn result was checked to exist");
            };
            let Verdict::Valid { score, notes } = &result.verdict else {
                unreachable!("a withdrawn result was checked to be valid");
            };
            result.verdict = Verdict::Withdrawn {
                score: score.clone(),
                notes: notes.clone(),
                withdrawn_by: number,
            };
            result.write(&self.setup.run)?;
            withdrawn_events.push((withdrawn, result.agent));
            if let (Some(owner), Some(owner_leg), Some(owner_leg_number)) =
                (result.agent, result.leg, result.leg_number)
            {
                withdrawn_owners.push((owner, owner_leg, owner_leg_number));
            }
        }
        judged.write(&self.setup.run)?;
        let mut event = judged.to_json_value();
        event["event"] = json!(EVENT_RESULT);
        if let Some(judge_spend_dollars) = judgment.spend_dollars {
            assert!(
                judge_spend_dollars.is_finite() && judge_spend_dollars >= 0.0,
                "validated judgment spend_dollars must be finite and non-negative"
            );
            event["judge_spend_dollars"] = json!(judge_spend_dollars);
        }
        self.journal.event(event)?;
        let added = self.results.len();
        self.results.push(judged);
        let Some(next_version) = self.commit_version.checked_add(1) else {
            unreachable!("commit version counter does not overflow");
        };
        self.commit_version = next_version;
        let previous_version = self.result_commit_versions.insert(number, next_version);
        assert!(
            previous_version.is_none(),
            "result {number} is recorded in commit_versions once"
        );
        for &(withdrawn, _) in &withdrawn_events {
            self.withdrawal_commit_versions.push(CommittedWithdrawal {
                commit_version: next_version,
                number: withdrawn,
                withdrawn_by: number,
            });
        }
        for (withdrawn, withdrawn_agent) in withdrawn_events {
            self.journal.event(json!({
                "event": "withdrawn",
                "number": withdrawn,
                "agent": withdrawn_agent,
                "withdrawn_by": number,
            }))?;
        }
        let prev_contains_number = match &self.standing {
            Standing::SingleDirection(held) => *held == Some(number),
            Standing::ParetoFrontier(numbers) | Standing::Catalog(numbers) => {
                numbers.contains(&number)
            }
        };
        self.standing_refresh()?;
        let global_advanced = !prev_contains_number
            && match &self.standing {
                Standing::SingleDirection(held) => *held == Some(number),
                Standing::ParetoFrontier(numbers) | Standing::Catalog(numbers) => {
                    numbers.contains(&number)
                }
            };
        if let Some((author_agent, sub_leg, _)) = author {
            if global_advanced {
                self.pool_consecutive_stalls = 0;
                self.baton_advance_epoch = self.baton_advance_epoch.saturating_add(1);
            }
            let agent_advanced = if self.setup.config.isolated {
                results::frontier(
                    self.results.iter().filter(|result| {
                        result.agent.is_none() || result.agent == Some(author_agent)
                    }),
                    &self.setup.package.judge.objective,
                )
                .iter()
                .any(|result| result.number == number)
            } else {
                global_advanced
            };
            if agent_advanced
                && let Some(slot) = self
                    .agents
                    .iter_mut()
                    .find(|entry| entry.number == author_agent)
            {
                slot.consecutive_stalls = 0;
                if slot.current_leg == sub_leg {
                    slot.leg_advanced_baton = true;
                }
            }
        }
        if let Some((author_agent, sub_leg, sub_leg_number)) = author {
            let text = match &self.results[added].verdict {
                Verdict::Valid { score, notes } => {
                    let Ok(notes_json) = serde_json::to_string(notes) else {
                        unreachable!("a string serializes");
                    };
                    let is_top = if self.setup.config.isolated {
                        results::frontier(
                            self.results.iter().filter(|result| {
                                result.agent.is_none()
                                    || (result.agent == Some(author_agent)
                                        && result.leg == Some(sub_leg))
                            }),
                            &self.setup.package.judge.objective,
                        )
                        .iter()
                        .any(|result| result.number == number)
                    } else {
                        match &self.standing {
                            Standing::SingleDirection(held) => *held == Some(number),
                            Standing::ParetoFrontier(numbers) | Standing::Catalog(numbers) => {
                                numbers.contains(&number)
                            }
                        }
                    };
                    let (label, detail) = match score {
                        Score::Measure { measure } => ("record", format!("measure {measure}")),
                        Score::Metrics { metrics } => {
                            ("frontier", results::format_metrics(metrics))
                        }
                        Score::Finding { dedup_key, tags } => {
                            let detail = if tags.is_empty() {
                                format!("dedup_key {dedup_key}")
                            } else {
                                format!("dedup_key {dedup_key}, {}", results::format_tags(tags))
                            };
                            ("finding", detail)
                        }
                    };
                    if is_top {
                        format!(
                            "Submission {sub_leg_number} is valid ({label}): {detail}. Notes: {notes_json}\n"
                        )
                    } else {
                        format!(
                            "Submission {sub_leg_number} is valid: {detail}. Notes: {notes_json}\n"
                        )
                    }
                }
                Verdict::Invalid {
                    failure_reason,
                    notes,
                } => {
                    let Ok(notes_json) = serde_json::to_string(notes) else {
                        unreachable!("a string serializes");
                    };
                    format!(
                        "Submission {sub_leg_number} is invalid ({}). Notes: {notes_json}\n",
                        failure_reason.as_str()
                    )
                }
                Verdict::Withdrawn { .. } | Verdict::Retracted { .. } => {
                    unreachable!("a new judgment is valid or invalid");
                }
            };
            self.deliver_to_agent_if_leg(
                author_agent,
                sub_leg,
                &format!("result-{sub_leg_number}"),
                &text,
            )?;
        }
        for (owner, owner_leg, owner_leg_number) in withdrawn_owners {
            let text = match author {
                Some((author_agent, sub_leg, sub_leg_number))
                    if author_agent == owner && sub_leg == owner_leg =>
                {
                    format!(
                        "Submission {owner_leg_number} was withdrawn by submission {sub_leg_number}.\n"
                    )
                }
                _ => format!("Submission {owner_leg_number} was withdrawn.\n"),
            };
            self.deliver_to_agent_if_leg(
                owner,
                owner_leg,
                &format!("withdrawn-{owner_leg_number}"),
                &text,
            )?;
        }
        Ok(())
    }

    fn sync_baton_disk(&self) -> Result<(), String> {
        match &self.setup.package.judge.objective {
            Objective::SingleDirection {
                direction,
                min_delta,
            } => {
                let best = results::record(&self.results, *direction, *min_delta);
                sync_record_baton(&self.setup.run, best)
            }
            Objective::ParetoFrontier { .. } => {
                let entries = results::frontier(&self.results, &self.setup.package.judge.objective);
                sync_frontier_baton(&self.setup.run, &entries)
            }
            Objective::Catalog => {
                let entries = results::frontier(&self.results, &self.setup.package.judge.objective);
                sync_catalog_baton(&self.setup.run, &entries)
            }
        }
    }

    fn standing_refresh(&mut self) -> Result<(), String> {
        match &self.setup.package.judge.objective {
            Objective::SingleDirection {
                direction,
                min_delta,
            } => self.record_refresh(*direction, *min_delta),
            Objective::ParetoFrontier { .. } => self.frontier_refresh(),
            Objective::Catalog => self.catalog_refresh(),
        }
    }

    fn catalog_refresh(&mut self) -> Result<(), String> {
        let entries = results::frontier(&self.results, &self.setup.package.judge.objective);
        let next_catalog: Vec<u64> = entries.iter().map(|result| result.number).collect();
        let Standing::Catalog(previous) = &mut self.standing else {
            unreachable!("objective matches standing");
        };
        if *previous == next_catalog {
            return Ok(());
        }
        *previous = next_catalog.clone();
        sync_catalog_baton(&self.setup.run, &entries)?;
        let at = since_epoch().as_secs();
        self.journal.event_at(
            json!({
                "event": EVENT_CATALOG,
                "numbers": next_catalog,
            }),
            at,
        )
    }

    fn frontier_refresh(&mut self) -> Result<(), String> {
        let entries = results::frontier(&self.results, &self.setup.package.judge.objective);
        let next_frontier: Vec<u64> = entries.iter().map(|result| result.number).collect();
        let Standing::ParetoFrontier(previous) = &mut self.standing else {
            unreachable!("objective matches standing");
        };
        if *previous == next_frontier {
            return Ok(());
        }
        *previous = next_frontier.clone();
        sync_frontier_baton(&self.setup.run, &entries)?;
        let at = since_epoch().as_secs();
        self.journal.event_at(
            json!({
                "event": EVENT_FRONTIER,
                "numbers": next_frontier,
            }),
            at,
        )
    }

    fn record_refresh(
        &mut self,
        direction: Direction,
        min_delta: Option<f64>,
    ) -> Result<(), String> {
        let best = results::record(&self.results, direction, min_delta).cloned();
        let Standing::SingleDirection(current) = self.standing else {
            unreachable!("objective matches standing");
        };
        if current == best.as_ref().map(|best| best.number) {
            return Ok(());
        }
        sync_record_baton(&self.setup.run, best.as_ref())?;
        let Some(best) = best else {
            self.standing = Standing::SingleDirection(None);
            let at = since_epoch().as_secs();
            return self
                .journal
                .event_at(json!({ "event": EVENT_RECORD_NONE }), at);
        };
        let Some(measure) = best.measure() else {
            unreachable!("the record is valid");
        };
        self.standing = Standing::SingleDirection(Some(best.number));
        let at = since_epoch().as_secs();
        self.journal.event_at(
            json!({
                "event": EVENT_RECORD,
                "number": best.number,
                "agent": best.agent,
                "measure": measure,
            }),
            at,
        )
    }

    fn agents_end(&mut self) -> Result<(), String> {
        for agent in &mut self.agents {
            agent.in_flight_referee = None;
            if matches!(agent.life, Life::Running(_)) {
                let Life::Running(running) = std::mem::replace(&mut agent.life, Life::Ended) else {
                    unreachable!("matched running agent");
                };
                stop_running_agent(self.setup.memory.as_ref(), agent.number, running)?;
            } else if agent.is_active() {
                agent.life = Life::Ended;
            }
        }
        Ok(())
    }

    fn judging_end(&mut self) -> Result<(), String> {
        let runtime = self.setup.judge_runtime();
        let mut first_error: Option<String> = None;
        if let Some(mut active) = self.rechecking.take()
            && let Err(error) = active.rechecking.kill(&runtime)
        {
            first_error = Some(error);
        }
        for mut item in std::mem::take(&mut self.preflighting) {
            if let Err(error) = item.preflighting.kill(&runtime)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        for mut item in std::mem::take(&mut self.judging) {
            if let Err(error) = item.judging.kill(&runtime)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        for (_, ready) in std::mem::take(&mut self.ready) {
            if let ReadyVerdict::Recheckable { scratch, .. } = ready.verdict
                && let Err(error) = scratch.cleanup()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn end_warn(&mut self) -> Result<(), String> {
        let warning = self.setup.config.end_warning();
        if self.end_warned || warning.is_zero() {
            return Ok(());
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left > warning {
            return Ok(());
        }
        self.end_warned = true;
        let minutes_left = left.as_secs().div_ceil(SECONDS_PER_MINUTE).max(1);
        let text = format!("The run ends in {minutes_left} min.\n");
        for agent in &mut self.agents {
            if agent.is_active() {
                inbox_deliver(agent, EVENT_END_WARNING, &text)?;
            }
        }
        self.journal.event(json!({
            "event": EVENT_END_WARNING,
            "minutes_left": minutes_left,
        }))
    }

    fn apply_extend(
        &mut self,
        add_minutes: Option<f64>,
        budget_dollars: Option<f64>,
        judge_concurrency: Option<u32>,
    ) -> Result<ControlReply, String> {
        if self.phase == Phase::Ending {
            return Ok(ControlReply::Error {
                error: format!(
                    "run {} is already ending; wait for it to finish, edit {} and run `smenos continue` instead",
                    self.setup.run.display(),
                    self.setup.run.join(CONFIG_FILE_NAME).display()
                ),
            });
        }
        if add_minutes.is_none() && budget_dollars.is_none() && judge_concurrency.is_none() {
            return Ok(ControlReply::Error {
                error: "give at least one of add_minutes, budget_dollars or judge_concurrency"
                    .to_owned(),
            });
        }
        if self.phase == Phase::DrainingJudges
            && (add_minutes.is_some() || budget_dollars.is_some())
        {
            return Ok(ControlReply::Error {
                error: format!(
                    "run {} is already ending (only --judge-concurrency can be changed while judging drains); wait for it to finish, edit {} and run `smenos continue` instead",
                    self.setup.run.display(),
                    self.setup.run.join(CONFIG_FILE_NAME).display()
                ),
            });
        }
        let (new_deadline, new_ends_at) = match add_minutes {
            Some(minutes) => {
                let delta = match validate_add_minutes(minutes) {
                    Ok(delta) => delta,
                    Err(error) => return Ok(ControlReply::Error { error }),
                };
                let (Some(next_deadline), Some(next_ends_at)) = (
                    self.deadline.checked_add(delta),
                    self.ends_at.checked_add(delta),
                ) else {
                    return Ok(ControlReply::Error {
                        error: format!(
                            "add_minutes is {minutes}, which overflows the run deadline; give fewer minutes"
                        ),
                    });
                };
                (next_deadline, next_ends_at)
            }
            None => (self.deadline, self.ends_at),
        };
        let new_budget = match budget_dollars {
            Some(budget) => {
                if !budget.is_finite() || budget <= self.budget_dollars {
                    return Ok(ControlReply::Error {
                        error: format!(
                            "budget_dollars {budget} must be greater than the current effective budget ${:.2}; give a higher finite amount",
                            self.budget_dollars
                        ),
                    });
                }
                budget
            }
            None => self.budget_dollars,
        };
        let new_judge_concurrency = match judge_concurrency {
            Some(value) => match self.setup.package.judge.check_concurrency(value) {
                Ok(()) => value,
                Err(error) => return Ok(ControlReply::Error { error }),
            },
            None => self.judge_concurrency,
        };
        assert!(
            new_judge_concurrency > 0,
            "validated judge_concurrency is at least one"
        );
        self.journal.event(json!({
            "event": EVENT_RUN_EXTENDED,
            "ends_at": new_ends_at.as_secs(),
            "budget_dollars": new_budget,
            "judge_concurrency": new_judge_concurrency,
        }))?;
        self.deadline = new_deadline;
        self.ends_at = new_ends_at;
        self.budget_dollars = new_budget;
        self.judge_concurrency = new_judge_concurrency;
        let now = Instant::now();
        let remaining = match self.phase {
            Phase::Running => self.deadline.saturating_duration_since(now),
            Phase::DrainingJudges => Duration::ZERO,
            Phase::Ending => unreachable!("extend rejected while ending"),
        };
        let warning = self.setup.config.end_warning();
        if add_minutes.is_some() && self.end_warned && !warning.is_zero() && remaining > warning {
            self.end_warned = false;
            let minutes_left = remaining.as_secs().div_ceil(SECONDS_PER_MINUTE).max(1);
            let text =
                format!("The run was extended: {minutes_left} min remain; continue normal work.\n");
            for agent in &mut self.agents {
                if agent.is_active() {
                    inbox_deliver(agent, EVENT_RUN_EXTENDED, &text)?;
                }
            }
        }
        let part_minutes = self.ends_at.as_secs().saturating_sub(self.part_start_at) as f64
            / SECONDS_PER_MINUTE as f64;
        let remaining_minutes = remaining.as_secs_f64() / SECONDS_PER_MINUTE as f64;
        Ok(ControlReply::Ok {
            ends_at: self.ends_at.as_secs(),
            remaining_minutes,
            part_minutes,
            budget_dollars: self.budget_dollars,
            judge_concurrency: self.judge_concurrency,
        })
    }

    fn validate_live_brief(&self, path: &Path) -> Result<String, String> {
        clean_absolute_path(path, "--brief", false)?;
        let lmeta = std::fs::symlink_metadata(path).map_err(|error| {
            format!(
                "cannot inspect brief {}: {error}; give a readable UTF-8 file",
                path.display()
            )
        })?;
        if lmeta.file_type().is_symlink() {
            return Err(format!(
                "brief {} is a symlink; give a regular UTF-8 brief file",
                path.display()
            ));
        }
        let canonical = path.canonicalize().map_err(|error| {
            format!(
                "cannot resolve brief {}: {error}; give a readable UTF-8 file",
                path.display()
            )
        })?;
        for auth_dir in &self.setup.auth_dirs {
            if paths_overlap(path, auth_dir) || paths_overlap(&canonical, auth_dir) {
                return Err(format!(
                    "brief {} overlaps a protected credential directory {}; place role briefs outside credential directories",
                    path.display(),
                    auth_dir.display()
                ));
            }
        }
        let bytes = read_regular_nofollow(path, LIVE_BRIEF_BYTES_MAX)?;
        let text = String::from_utf8(bytes).map_err(|_| {
            format!(
                "{} is not UTF-8 text; give a readable UTF-8 brief file",
                path.display()
            )
        })?;
        if text.trim().is_empty() {
            return Err(format!(
                "brief {} is blank; write the role brief in it",
                path.display()
            ));
        }
        Ok(text)
    }

    fn validate_live_agent_update(
        &self,
        update: &LiveAgentUpdate,
    ) -> Result<(Option<ResolvedBriefUpdate>, Option<PathBuf>), String> {
        if self.phase != Phase::Running || Instant::now() >= self.deadline {
            return Err(format!(
                "run {} is already ending or draining; wait for it to finish, edit {} and run `smenos continue` instead",
                self.setup.run.display(),
                self.setup.run.join(CONFIG_FILE_NAME).display()
            ));
        }
        if update.agent == 0 || update.agent > self.setup.config.agents {
            return Err(format!(
                "agent {} is out of range 1..={}; check `smenos status`",
                update.agent, self.setup.config.agents
            ));
        }
        if let Some(name) = update.role.as_deref() {
            if self.setup.slot_roles.is_none() {
                return Err(
                    "this run has no roles configured; omit --role or configure roles before `smenos continue`"
                        .to_owned(),
                );
            }
            if name.len() > LIVE_FIELD_BYTES_MAX {
                return Err(format!(
                    "--role exceeds {LIVE_FIELD_BYTES_MAX} bytes; give a shorter role name"
                ));
            }
            validate_role_name(name)?;
        }
        let brief_update = match &update.brief {
            Some(BriefUpdate::Set(path)) => {
                if self.setup.slot_roles.is_none() {
                    return Err(
                        "this run has no roles configured; omit --brief or configure roles before `smenos continue`"
                            .to_owned(),
                    );
                }
                Some(ResolvedBriefUpdate::Set(self.validate_live_brief(path)?))
            }
            Some(BriefUpdate::Clear) => {
                if self.setup.slot_roles.is_none() {
                    return Err(
                        "this run has no roles configured; omit --no-brief or configure roles before `smenos continue`"
                            .to_owned(),
                    );
                }
                Some(ResolvedBriefUpdate::Clear)
            }
            None => None,
        };
        if let Some(model) = update.model.as_deref() {
            if model.trim().is_empty() {
                return Err("--model is blank; give a non-empty model name".to_owned());
            }
            if model.len() > LIVE_FIELD_BYTES_MAX {
                return Err(format!(
                    "--model exceeds {LIVE_FIELD_BYTES_MAX} bytes; give a shorter model name"
                ));
            }
        }
        if let Some(effort) = update.reasoning_effort.as_deref() {
            if effort.trim().is_empty() {
                return Err(
                    "--reasoning-effort is blank; give a non-empty reasoning effort".to_owned(),
                );
            }
            if effort.len() > LIVE_FIELD_BYTES_MAX {
                return Err(format!(
                    "--reasoning-effort exceeds {LIVE_FIELD_BYTES_MAX} bytes; give a shorter value"
                ));
            }
        }
        if let Some(prices) = update.prices.as_ref() {
            prices_check(prices, None)?;
        }
        let resolved_auth = match (&update.auth_file, &update.account) {
            (None, None) => None,
            (provided_path, account_opt) => {
                if let Some(account) = account_opt {
                    validate_account_name(account)?;
                }
                let candidate = match provided_path {
                    Some(path) => path.clone(),
                    None => {
                        let Some(account) = account_opt.as_deref() else {
                            unreachable!("matched Some account or auth_file");
                        };
                        resolve_account_auth_file(account)?
                    }
                };
                let provider = self.setup.effective_runner(update.agent).provider;
                if let Some(account) = account_opt.as_deref()
                    && std::fs::symlink_metadata(&candidate).is_err()
                {
                    return Err(format!(
                        "account {account:?} has no login file at {}; run `{}`",
                        candidate.display(),
                        login_command_hint(provider, account)
                    ));
                }
                let agent_bwrap = (self.setup.config.sandbox == SandboxMode::Bwrap)
                    .then_some(self.setup.bwrap.as_ref())
                    .flatten();
                let canonical = canonicalize_auth_file(
                    &candidate,
                    &self.setup.run,
                    &self.setup.package.directory,
                    agent_bwrap,
                )?;
                Some(canonical)
            }
        };
        if let Some(message) = update.message.as_deref()
            && message.trim().is_empty()
        {
            return Err("--message is blank; give a non-empty message".to_owned());
        }
        Ok((brief_update, resolved_auth))
    }

    fn apply_slot_overrides(
        &mut self,
        update: LiveAgentUpdate,
        brief_update: Option<ResolvedBriefUpdate>,
        resolved_auth: Option<PathBuf>,
    ) {
        let agent = update.agent;
        let index = agent as usize - 1;
        if let Some(roles) = &mut self.setup.slot_roles {
            if let Some(name) = update.role {
                roles[index].name = name;
            }
            match brief_update {
                Some(ResolvedBriefUpdate::Set(brief)) => {
                    roles[index].brief = Some(brief);
                }
                Some(ResolvedBriefUpdate::Clear) => {
                    roles[index].brief = None;
                }
                None => {}
            }
        } else {
            assert!(
                update.role.is_none() && brief_update.is_none(),
                "role and brief updates require configured slot_roles"
            );
        }
        if let Some(canonical_auth) = resolved_auth {
            if let Some(parent) = canonical_auth.parent() {
                self.setup.auth_dirs.push(parent.to_path_buf());
            }
            if let Ok(real) = canonical_auth.canonicalize()
                && let Some(parent) = real.parent()
            {
                self.setup.auth_dirs.push(parent.to_path_buf());
            }
            if let Some(proxy) = &self.setup.proxy
                && self.setup.config.sandbox == SandboxMode::Bwrap
            {
                proxy.update_agent_auth_file(agent, canonical_auth.clone());
            }
            self.setup.slot_overrides[index].auth_file = Some(canonical_auth.clone());
            let provider = self.setup.effective_runner(agent).provider;
            self.agents[index].credential = Some(CredentialIdentity {
                provider,
                auth_file: resolve_auth_file_identity(&canonical_auth),
            });
        }
        let slot = &mut self.setup.slot_overrides[index];
        if let Some(model) = update.model {
            slot.model = Some(model);
        }
        if let Some(effort) = update.reasoning_effort {
            slot.reasoning_effort = Some(effort);
        }
        if let Some(prices) = update.prices {
            slot.prices = Some(prices);
        }
    }

    fn apply_replace(&mut self, mut update: LiveAgentUpdate) -> Result<ControlReply, String> {
        let (brief_text, resolved_auth) = match self.validate_live_agent_update(&update) {
            Ok(validated) => validated,
            Err(error) => return Ok(ControlReply::Error { error }),
        };
        let agent = update.agent;
        let message = update.message.take();
        let index = agent as usize - 1;
        let old_leg = self.agents[index].current_leg;
        let Some(new_leg) = old_leg.checked_add(1) else {
            return Ok(ControlReply::Error {
                error: "agent leg counter reached maximum value".to_owned(),
            });
        };
        self.agents[index].in_flight_referee = None;
        if let Life::Running(running) = std::mem::replace(&mut self.agents[index].life, Life::Ended)
        {
            stop_running_agent(self.setup.memory.as_ref(), agent, running)?;
        }
        self.agent_journal_read(index)?;
        self.spool_accept()?;
        reset_agent_spool_directory(&self.setup.run, agent)?;
        let tokens = self.agents[index].journal.tokens();
        let old_prices = self.setup.effective_prices(agent).clone();
        let old_fallback_model = self.setup.effective_model(agent).to_owned();
        let session_dollars =
            self.agents[index]
                .spend_state
                .current_session_dollars(tokens, &old_prices, agent)?;
        let (active_model, active_prices) = match self.agents[index].spend_state.active_epoch() {
            Some(epoch) => (epoch.model.clone(), epoch.prices.clone()),
            None => (old_fallback_model, old_prices.clone()),
        };
        let session = session_directory(&self.setup.run, agent);
        write_session_leg(&self.setup.run, agent, old_leg)?;
        self.apply_slot_overrides(update, brief_text, resolved_auth);
        let new_model = self.setup.effective_model(agent).to_owned();
        let new_prices = self.setup.effective_prices(agent).clone();
        let new_role = self
            .setup
            .effective_role(agent)
            .map(|(name, _)| name.to_owned());
        let new_epoch = AgentEpoch {
            agent,
            model: new_model.clone(),
            prices: new_prices.clone(),
            tokens: TokenCounts::default(),
        };
        let trace_path = self
            .setup
            .run
            .join(TRACES_DIRECTORY_NAME)
            .join(format!("{agent}.jsonl"));
        let trace_offset = std::fs::metadata(&trace_path).map_or(0, |meta| meta.len());
        self.agents[index].current_leg = new_leg;
        self.agents[index].leg_submissions = 0;
        self.agents[index].leg_advanced_baton = false;
        self.agents[index].leg_seed_baton_epoch = self.baton_advance_epoch;
        self.agents[index].leg_resumed = false;
        self.agents[index].leg_cap_warned = false;
        self.agents[index].latched_hard_cap = None;
        self.agents[index].leg_trace_start_offset = trace_offset;
        self.agents[index].leg_start_at = since_epoch().as_secs();
        self.agents[index].last_referee_ctx = 0;
        self.agents[index].last_referee_tool_calls = 0;
        self.agents[index].last_referee_at = Instant::now();
        self.agents[index].task_hints = LegTaskHints::default();
        self.agents[index].journal = AgentJournal::new(session.join(AGENT_JOURNAL_FILE_NAME));
        self.agents[index]
            .spend_state
            .apply_replaced(session_dollars, Some(&new_epoch), agent)?;
        self.agents[index].has_session = false;
        self.agents[index].restart_times.clear();
        self.agents[index].continue_streak = 0;
        self.agents[index].unhealthy_streak = 0;
        let mut event = json!({
            "event": EVENT_AGENT_REPLACED,
            "agent": agent,
            "leg": new_leg,
            "live": true,
            "model": active_model,
            "prices": active_prices,
            "input_tokens": tokens.input_tokens,
            "cached_input_tokens": tokens.cached_input_tokens,
            "output_tokens": tokens.output_tokens,
            "dollars": session_dollars,
            "new_epoch": new_epoch,
            "trace_offset": trace_offset,
        });
        if let Some(role) = &new_role {
            event["role"] = json!(role);
        }
        self.journal.event(event)?;
        retire_session_directory(&self.setup.run, agent)?;
        write_session_leg_unseeded(&self.setup.run, agent)?;
        let mut initial_notice = String::new();
        if self.end_warned {
            let minutes_left = self
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs()
                .div_ceil(SECONDS_PER_MINUTE)
                .max(1);
            initial_notice.push_str(&format!(
                "{minutes_left} min remain in this part; keep your work concise.\n"
            ));
        }
        if let Some(message) = message {
            initial_notice.push_str(&message);
            if !initial_notice.ends_with('\n') {
                initial_notice.push('\n');
            }
        }
        if self.setup.config.relay.is_some() {
            if let Err(error) = self.setup.session_create_dirs(agent) {
                return Ok(ControlReply::Error { error });
            }
            if let Err(error) = self.seed_leg_workspace(index) {
                return Ok(ControlReply::Error { error });
            }
            if let Err(error) = self
                .setup
                .session_refresh_with_hints(agent, &self.agents[index].task_hints)
            {
                return Ok(ControlReply::Error { error });
            }
            if let Err(error) = write_session_leg(&self.setup.run, agent, new_leg) {
                return Ok(ControlReply::Error { error });
            }
            self.agents[index].has_session = true;
            if !initial_notice.is_empty()
                && let Err(error) =
                    inbox_deliver(&mut self.agents[index], INBOX_MODIFY_KIND, &initial_notice)
            {
                return Ok(ControlReply::Error { error });
            }
            if let Err(error) = self.prepare_and_start_leg(index) {
                return Ok(ControlReply::Error { error });
            }
        } else {
            if let Err(error) = self
                .setup
                .session_create_with_hints(agent, &self.agents[index].task_hints)
            {
                return Ok(ControlReply::Error { error });
            }
            if let Err(error) = write_session_leg(&self.setup.run, agent, new_leg) {
                return Ok(ControlReply::Error { error });
            }
            self.agents[index].has_session = true;
            if !initial_notice.is_empty()
                && let Err(error) =
                    inbox_deliver(&mut self.agents[index], INBOX_MODIFY_KIND, &initial_notice)
            {
                return Ok(ControlReply::Error { error });
            }
            if let Err(error) = self.agent_start(index) {
                return Ok(ControlReply::Error { error });
            }
        }
        Ok(ControlReply::AgentReplaced {
            agent,
            role: new_role,
            model: new_model,
            prices: new_prices,
        })
    }

    fn apply_modify(
        &mut self,
        mut update: LiveAgentUpdate,
        restart: bool,
    ) -> Result<ControlReply, String> {
        if update.role.is_none()
            && update.brief.is_none()
            && update.model.is_none()
            && update.reasoning_effort.is_none()
            && update.prices.is_none()
            && update.message.is_none()
            && !restart
        {
            return Ok(ControlReply::Error {
                error: format!(
                    "give at least one of --brief, --no-brief, --role, --model, --reasoning-effort, --prices, --message or --restart; use `{MODIFY_USAGE}`"
                ),
            });
        }
        let (brief_text, resolved_auth) = match self.validate_live_agent_update(&update) {
            Ok(validated) => validated,
            Err(error) => return Ok(ControlReply::Error { error }),
        };
        assert!(
            resolved_auth.is_none(),
            "modify never overrides account auth_file"
        );
        let agent = update.agent;
        let message = update.message.take();
        let index = agent as usize - 1;
        let was_active = self.agents[index].is_active();
        let old_model = self.setup.effective_model(agent).to_owned();
        let old_effort = self.setup.effective_reasoning_effort(agent).to_owned();
        let old_prices = self.setup.effective_prices(agent).clone();
        let model_changed = update
            .model
            .as_deref()
            .is_some_and(|value| value != old_model);
        let effort_changed = update
            .reasoning_effort
            .as_deref()
            .is_some_and(|value| value != old_effort);
        let prices_changed = update
            .prices
            .as_ref()
            .is_some_and(|value| value != &old_prices);
        let need_restart = restart || model_changed || effort_changed || prices_changed;
        if !need_restart && !was_active {
            return Ok(ControlReply::Error {
                error: format!(
                    "agent {agent} is not active; pass --restart or use `smenos replace {} {agent}` to start it again",
                    self.setup.run.display()
                ),
            });
        }
        let saved_role = self
            .setup
            .slot_roles
            .as_ref()
            .map(|roles| roles[index].clone());
        let saved_override = self.setup.slot_overrides[index].clone();
        if need_restart {
            self.agents[index].in_flight_referee = None;
            if let Life::Running(running) =
                std::mem::replace(&mut self.agents[index].life, Life::Ended)
            {
                stop_running_agent(self.setup.memory.as_ref(), agent, running)?;
            }
            self.agent_journal_read(index)?;
        }
        self.apply_slot_overrides(update, brief_text, None);
        let task_changed = match self
            .setup
            .session_refresh_with_hints(agent, &self.agents[index].task_hints)
        {
            Ok(changed) => changed,
            Err(error) => {
                if let (Some(roles), Some(previous)) = (&mut self.setup.slot_roles, saved_role) {
                    roles[index] = previous;
                }
                self.setup.slot_overrides[index] = saved_override;
                return Ok(ControlReply::Error { error });
            }
        };
        let new_model = self.setup.effective_model(agent).to_owned();
        let new_prices = self.setup.effective_prices(agent).clone();
        let new_role = self
            .setup
            .effective_role(agent)
            .map(|(name, _)| name.to_owned());
        let mut notice = String::new();
        if !was_active && need_restart && self.end_warned {
            let minutes_left = self
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs()
                .div_ceil(SECONDS_PER_MINUTE)
                .max(1);
            notice.push_str(&format!(
                "{minutes_left} min remain in this part; keep your work concise.\n"
            ));
        }
        let post_reset_message = message.clone();
        if task_changed {
            notice.push_str(INBOX_MODIFIED_TASK_CHANGED);
        }
        if let Some(message) = message {
            notice.push_str(&message);
            if !notice.ends_with('\n') {
                notice.push('\n');
            }
        }
        if !notice.is_empty()
            && let Err(error) = inbox_deliver(&mut self.agents[index], INBOX_MODIFY_KIND, &notice)
        {
            if let (Some(roles), Some(previous)) = (&mut self.setup.slot_roles, saved_role) {
                roles[index] = previous;
            }
            self.setup.slot_overrides[index] = saved_override;
            let _ = self
                .setup
                .session_refresh_with_hints(agent, &self.agents[index].task_hints);
            return Ok(ControlReply::Error { error });
        }
        let new_epoch = if model_changed || prices_changed {
            let epoch = AgentEpoch {
                agent,
                model: new_model.clone(),
                prices: new_prices.clone(),
                tokens: self.agents[index].journal.tokens(),
            };
            self.agents[index].spend_state.apply_start_epoch(&epoch)?;
            Some(epoch)
        } else {
            None
        };
        let mut event = json!({
            "event": EVENT_AGENT_MODIFIED,
            "agent": agent,
            "model": new_model,
            "task_changed": task_changed,
            "restarted": need_restart,
        });
        if let Some(role) = &new_role {
            event["role"] = json!(role);
        }
        if let Some(epoch) = &new_epoch {
            event["agent_epoch"] = json!(epoch);
        }
        self.journal.event(event)?;
        if need_restart {
            self.agents[index].restart_times.clear();
            self.agents[index].continue_streak = 0;
            self.agents[index].unhealthy_streak = 0;
            match self.pending_hard_leg_cap_reason(index) {
                Ok(Some(hard_reason)) => {
                    let formatted = post_reset_message.map(|mut msg| {
                        if !msg.ends_with('\n') {
                            msg.push('\n');
                        }
                        msg
                    });
                    if let Err(error) =
                        self.reset_agent_leg_with_notice(index, hard_reason, formatted.as_deref())
                    {
                        return Ok(ControlReply::Error { error });
                    }
                }
                Ok(None) => {
                    if self.setup.config.relay.is_some()
                        && let Err(error) = self.leg_cap_warn(index)
                    {
                        return Ok(ControlReply::Error { error });
                    }
                    if let Err(error) = self.agent_start(index) {
                        return Ok(ControlReply::Error { error });
                    }
                }
                Err(error) => return Ok(ControlReply::Error { error }),
            }
        }
        Ok(ControlReply::AgentModified {
            agent,
            role: new_role,
            model: new_model,
            prices: new_prices,
            task_changed,
            restarted: need_restart,
        })
    }

    fn control_handle(&mut self, mut stream: UnixStream) -> Result<(), String> {
        let _ = stream.set_nonblocking(false);
        if self.phase == Phase::Ending {
            control_write_reply(
                &mut stream,
                &ControlReply::Error {
                    error: format!(
                        "run {} is already ending; wait for it to finish, edit {} and run `smenos continue` instead",
                        self.setup.run.display(),
                        self.setup.run.join(CONFIG_FILE_NAME).display()
                    ),
                },
            );
            return Ok(());
        }
        let raw = match control_read_line_capped(
            &mut stream,
            CONTROL_REQUEST_BYTES_MAX,
            CONTROL_SERVER_IO_TIMEOUT,
        ) {
            Ok(raw) => raw,
            Err(error) => {
                control_write_reply(&mut stream, &ControlReply::Error { error });
                return Ok(());
            }
        };
        let request: ControlRequest = match serde_json::from_slice(&raw) {
            Ok(request) => request,
            Err(error) => {
                control_write_reply(
                    &mut stream,
                    &ControlReply::Error {
                        error: format!("invalid control request: {error}"),
                    },
                );
                return Ok(());
            }
        };
        let reply = match request {
            ControlRequest::Stop => {
                self.interrupted.store(true, Ordering::Relaxed);
                ControlReply::Stopped
            }
            ControlRequest::Extend {
                add_minutes,
                budget_dollars,
                judge_concurrency,
            } => self.apply_extend(add_minutes, budget_dollars, judge_concurrency)?,
            ControlRequest::Replace {
                agent,
                role,
                brief,
                no_brief,
                model,
                reasoning_effort,
                prices,
                account,
                auth_file,
                message,
            } => match BriefUpdate::from_wire(brief, no_brief) {
                Ok(brief) => self.apply_replace(LiveAgentUpdate {
                    agent,
                    role,
                    brief,
                    model,
                    reasoning_effort,
                    prices,
                    account,
                    auth_file,
                    message,
                })?,
                Err(error) => ControlReply::Error { error },
            },
            ControlRequest::Modify {
                agent,
                role,
                brief,
                no_brief,
                model,
                reasoning_effort,
                prices,
                message,
                restart,
            } => match BriefUpdate::from_wire(brief, no_brief) {
                Ok(brief) => self.apply_modify(
                    LiveAgentUpdate {
                        agent,
                        role,
                        brief,
                        model,
                        reasoning_effort,
                        prices,
                        account: None,
                        auth_file: None,
                        message,
                    },
                    restart,
                )?,
                Err(error) => ControlReply::Error { error },
            },
        };
        control_write_reply(&mut stream, &reply);
        Ok(())
    }

    fn control_poll(&mut self) -> Result<(), String> {
        let mut accepted = Vec::new();
        if let Some(control) = &self.control {
            for _ in 0..CONTROL_ACCEPT_MAX_PER_TICK {
                match control.listener.accept() {
                    Ok((stream, _)) => accepted.push(stream),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                    Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
        for stream in accepted {
            self.control_handle(stream)?;
        }
        Ok(())
    }

    fn spawn_interrupt_watcher() -> Arc<AtomicBool> {
        let interrupted = Arc::new(AtomicBool::new(false));
        let closed = Arc::clone(&interrupted);
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            closed.store(true, Ordering::Relaxed);
        });
        interrupted
    }

    fn model_endpoint_for_referee(&self, agent: u32) -> ModelEndpoint {
        let native = self.setup.effective_runner(agent);
        let effort = self
            .setup
            .config
            .relay
            .as_ref()
            .map_or(native.reasoning_effort, |relay| {
                relay.referee_reasoning_effort.as_str()
            });
        let timeout_secs = self
            .setup
            .config
            .agent
            .get("model_call_seconds_max")
            .and_then(Value::as_u64)
            .filter(|&secs| secs > 0)
            .unwrap_or(600);
        ModelEndpoint {
            provider: native.provider,
            model: native.model.to_owned(),
            reasoning_effort: effort.to_owned(),
            api_base: native.api_base.to_owned(),
            auth_base: native.auth_base.map(str::to_owned),
            auth_file: native.auth_file.to_path_buf(),
            max_output_tokens: native.max_output_tokens,
            timeout: Duration::from_secs(timeout_secs),
        }
    }

    fn record_referee_tokens(&mut self, agent: u32, tokens: TokenCounts) -> Result<f64, String> {
        tokens.validate(&format!("agent {agent} referee usage"))?;
        let prices = self.setup.effective_prices(agent);
        let call_dollars = tokens.dollars(prices)?;
        self.referee_spent = add_finite_dollars(self.referee_spent, call_dollars, "referee spend")?;
        Ok(call_dollars)
    }

    fn effective_stalls(&self, index: usize) -> u32 {
        if self.setup.config.isolated {
            self.agents[index].consecutive_stalls
        } else {
            assert!(
                self.setup.config.agents >= 1,
                "validated agents is at least one"
            );
            self.pool_consecutive_stalls / self.setup.config.agents
        }
    }

    fn referee_headroom_floor(&self, index: usize) -> u64 {
        let Some(window) = self.setup.config.context_window_tokens() else {
            return 0;
        };
        u64::from(self.effective_stalls(index).min(4)).saturating_mul(window / 10)
    }

    fn has_unsettled_submission(&self, agent: u32, leg: u64) -> bool {
        self.preflight_pending
            .iter()
            .any(|item| item.agent == agent && item.leg == leg)
            || self
                .preflighting
                .iter()
                .any(|item| item.accepted.agent == agent && item.accepted.leg == leg)
            || self
                .pending
                .values()
                .any(|item| item.agent == agent && item.leg == leg)
            || self
                .judging
                .iter()
                .any(|item| item.accepted.agent == agent && item.accepted.leg == leg)
            || self
                .ready
                .values()
                .any(|item| item.agent == agent && item.leg == leg)
            || self
                .rechecking
                .as_ref()
                .is_some_and(|active| active.agent == agent && active.leg == leg)
            || self
                .usage_limited
                .iter()
                .any(|&(_, owner, sub_leg, _)| owner == agent && sub_leg == leg)
    }

    fn hard_leg_cap_reason(&mut self, index: usize) -> Result<Option<LegResetReason>, String> {
        let Some(relay) = &self.setup.config.relay else {
            return Ok(None);
        };
        let leg_budget_dollars = relay.leg_budget_dollars;
        self.agent_journal_read(index)?;
        let number = self.agents[index].number;
        let tokens = self.agents[index].journal.tokens();
        let prices = self.setup.effective_prices(number);
        let leg_dollars = self.agents[index]
            .spend_state
            .current_session_dollars(tokens, prices, number)?;
        if reached_budget_cap(leg_dollars, leg_budget_dollars) {
            return Ok(Some(LegResetReason::LegBudget));
        }
        if let Some(window) = self.setup.config.context_window_tokens()
            && self.agents[index].journal.peak_context_tokens() >= window
        {
            return Ok(Some(LegResetReason::ContextWindow));
        }
        Ok(None)
    }

    fn leg_cap_warning_trigger(
        &mut self,
        index: usize,
    ) -> Result<Option<(&'static str, u64)>, String> {
        let Some(relay) = &self.setup.config.relay else {
            return Ok(None);
        };
        let Some(min_pct) = relay.warning_percent() else {
            return Ok(None);
        };
        let leg_budget_dollars = relay.leg_budget_dollars;
        self.agent_journal_read(index)?;
        let number = self.agents[index].number;
        let tokens = self.agents[index].journal.tokens();
        let prices = self.setup.effective_prices(number);
        let leg_dollars = self.agents[index]
            .spend_state
            .current_session_dollars(tokens, prices, number)?;
        if reached_budget_cap(leg_dollars, leg_budget_dollars) {
            return Ok(None);
        }
        let window = self.setup.config.context_window_tokens();
        let peak_ctx = self.agents[index].journal.peak_context_tokens();
        if window.is_some_and(|limit| peak_ctx >= limit) {
            return Ok(None);
        }
        let last_ctx = self.agents[index].journal.last_context_tokens();
        let budget_pct = reached_budget_percent(leg_dollars, leg_budget_dollars, min_pct);
        let ctx_pct = window.and_then(|limit| reached_context_percent(last_ctx, limit, min_pct));
        Ok(match (budget_pct, ctx_pct) {
            (Some(b), Some(c)) if c > b => Some(("context_window", c)),
            (Some(b), _) => Some(("leg_budget", b)),
            (None, Some(c)) => Some(("context_window", c)),
            (None, None) => None,
        })
    }

    fn leg_cap_warn(&mut self, index: usize) -> Result<(), String> {
        if self.agents[index].leg_cap_warned || !self.agents[index].has_session {
            return Ok(());
        }
        let Some((reason, percent)) = self.leg_cap_warning_trigger(index)? else {
            return Ok(());
        };
        self.agents[index].leg_cap_warned = true;
        let text = leg_cap_warning_message(reason, percent);
        let number = self.agents[index].number;
        let leg = self.agents[index].current_leg;
        self.journal.event(json!({
            "event": EVENT_LEG_CAP_WARNING,
            "agent": number,
            "leg": leg,
            "reason": reason,
            "percent": percent,
        }))?;
        write_leg_cap_warning_inbox_idempotent(&self.agents[index].session, leg, &text)?;
        self.agents[index].continue_streak = 0;
        match &mut self.agents[index].life {
            Life::WaitingContinue { after } => *after = Instant::now(),
            Life::WaitingRefereeContinue { after } => *after = None,
            _ => {}
        }
        write_warned_leg_marker(&self.setup.run, number, leg)
    }

    fn pending_hard_leg_cap_reason(
        &mut self,
        index: usize,
    ) -> Result<Option<LegResetReason>, String> {
        if self.setup.config.relay.is_none() {
            return Ok(None);
        }
        self.agent_journal_read(index)?;
        if let Some(latched) = self.agents[index].latched_hard_cap.take() {
            return Ok(Some(latched.reason));
        }
        let number = self.agents[index].number;
        let current_leg = self.agents[index].current_leg;
        if let Some(persisted) = read_latched_leg_reason(&self.setup.run, number, current_leg)? {
            return Ok(Some(persisted));
        }
        self.hard_leg_cap_reason(index)
    }

    fn poll_hard_leg_cap(&mut self, index: usize) -> Result<Option<LegResetReason>, String> {
        self.agent_journal_read(index)?;
        let number = self.agents[index].number;
        if let Some(mut latched) = self.agents[index].latched_hard_cap.take() {
            if !matches!(self.agents[index].life, Life::Running(_)) {
                return Ok(Some(latched.reason));
            }
            if self.agents[index].journal.tokens() != latched.tokens_at_cap
                || self.agents[index].journal.tool_calls != latched.tool_calls_at_cap
            {
                return Ok(Some(latched.reason));
            }
            let now = Instant::now();
            if now >= latched.deadline {
                return Ok(Some(latched.reason));
            }
            let scan_deadline = (now + POLL_PAUSE).min(latched.deadline);
            let current_staging =
                spool::inflight_submit_staging_dirs(&self.setup.run, number, scan_deadline);
            let mut next_tracked = BTreeMap::new();
            for (name, prev) in &latched.tracked_staging {
                if let Some(cur) = current_staging.get(name)
                    && cur.dev == prev.dev
                    && cur.ino == prev.ino
                    && cur.bytes > prev.bytes
                {
                    next_tracked.insert(name.clone(), *cur);
                }
            }
            if !next_tracked.is_empty() {
                latched.tracked_staging = next_tracked;
                self.agents[index].latched_hard_cap = Some(latched);
                return Ok(None);
            }
            return Ok(Some(latched.reason));
        }
        let Some(reason) = self.hard_leg_cap_reason(index)? else {
            return Ok(None);
        };
        if !matches!(self.agents[index].life, Life::Running(_)) {
            return Ok(Some(reason));
        }
        let Some(timeout_secs) = self.setup.config.bash_timeout_seconds() else {
            return Ok(Some(reason));
        };
        let now = Instant::now();
        let Some(deadline) = now.checked_add(Duration::from_secs(timeout_secs)) else {
            return Ok(Some(reason));
        };
        if now >= deadline {
            return Ok(Some(reason));
        }
        let scan_deadline = (now + POLL_PAUSE).min(deadline);
        let tracked_staging =
            spool::inflight_submit_staging_dirs(&self.setup.run, number, scan_deadline);
        if tracked_staging.is_empty() {
            return Ok(Some(reason));
        }
        write_latched_leg_marker(
            &self.setup.run,
            number,
            self.agents[index].current_leg,
            &reason,
        )?;
        self.agents[index].latched_hard_cap = Some(LatchedHardCap {
            reason,
            tokens_at_cap: self.agents[index].journal.tokens(),
            tool_calls_at_cap: self.agents[index].journal.tool_calls,
            deadline,
            tracked_staging,
        });
        Ok(None)
    }

    fn can_trigger_referee(&self, index: usize) -> bool {
        let Some(relay) = &self.setup.config.relay else {
            return false;
        };
        let agent = &self.agents[index];
        agent.in_flight_referee.is_none()
            && agent.journal.tool_calls >= relay.min_tool_calls
            && agent.journal.peak_context_tokens() >= self.referee_headroom_floor(index)
            && !self.has_unsettled_submission(agent.number, agent.current_leg)
    }

    fn spawn_referee_check(&mut self, index: usize, trigger: RefereeTrigger) {
        assert!(
            self.agents[index].in_flight_referee.is_none(),
            "at most one referee check in flight per agent"
        );
        let agent = self.agents[index].number;
        let current_leg = self.agents[index].current_leg;
        let leg_trace_start_offset = self.agents[index].leg_trace_start_offset;
        let leg_start_at = self.agents[index].leg_start_at;
        let agent_is_running = matches!(self.agents[index].life, Life::Running(_));
        let ctx_at_trigger = self.agents[index].journal.last_context_tokens();
        let tool_calls_at_trigger = self.agents[index].journal.tool_calls;
        let trace_path = self
            .setup
            .run
            .join(TRACES_DIRECTORY_NAME)
            .join(format!("{agent}.jsonl"));
        let isolated = self.setup.config.isolated;
        let objective = self.setup.package.judge.objective.clone();
        let all_results = self.results.clone();
        let problem = self.setup.package.problem.clone();
        let endpoint = self.model_endpoint_for_referee(agent);

        let handle = std::thread::spawn(move || {
            let digest = referee::build_leg_digest(
                &trace_path,
                leg_trace_start_offset,
                leg_start_at,
                agent_is_running,
                agent,
                current_leg,
                isolated,
                &objective,
                &all_results,
            );
            referee::evaluate_referee(&endpoint, &problem, &objective, &digest)
        });

        self.agents[index].in_flight_referee = Some(InFlightReferee {
            leg: current_leg,
            trigger,
            ctx_at_trigger,
            tool_calls_at_trigger,
            handle,
        });
    }

    fn resume_after_referee_continue(&mut self, index: usize) -> Result<(), String> {
        let Life::WaitingRefereeContinue { after } = self.agents[index].life else {
            return Ok(());
        };
        if let Some(hard_reason) = self.pending_hard_leg_cap_reason(index)? {
            return self.reset_agent_leg(index, hard_reason);
        }
        let number = self.agents[index].number;
        let now = Instant::now();
        let left = self.deadline.saturating_duration_since(now);
        if left < self.setup.config.continue_min() {
            self.agents[index].life = Life::Finished;
            self.agents[index].continue_streak = 0;
            return self.journal.event(json!({
                "event": EVENT_AGENT_FINISHED,
                "agent": number,
            }));
        }
        if let Some(after) = after
            && now < after
        {
            self.agents[index].life = Life::WaitingContinue { after };
            return Ok(());
        }
        if now < self.deadline {
            if self.setup.config.relay.is_some() {
                self.leg_cap_warn(index)?;
            }
            let text = if self.agents[index].continue_streak > 0 {
                continue_notice_with_prefix(&self.setup.config, INBOX_CONTINUES_BACKOFF)
            } else if after.is_some() {
                continue_notice(&self.setup.config, INBOX_CONTINUES)
            } else {
                continue_notice(&self.setup.config, INBOX_CONTINUE_IMMEDIATE)
            };
            inbox_put_to(&self.agents[index], EXIT_CONTINUE, &text)?;
            self.agents[index].leg_resumed = true;
            self.agent_start(index)?;
        }
        Ok(())
    }

    fn seed_leg_workspace(&mut self, index: usize) -> Result<(), String> {
        self.agents[index].leg_seed_baton_epoch = self.baton_advance_epoch;
        let agent = self.agents[index].number;
        let new_leg = self.agents[index].current_leg;
        let work_dir = session_directory(&self.setup.run, agent).join(WORK_DIRECTORY_NAME);
        if self.setup.config.isolated {
            if let Some(seed) = self.results.iter().find(|result| {
                result.number == STARTING_RECORD_NUMBER
                    && result.agent.is_none()
                    && result.is_valid()
            }) {
                let names: Vec<String> = seed
                    .files
                    .iter()
                    .filter(|name| {
                        !matches!(
                            self.setup.package.judge.objective,
                            Objective::SingleDirection { .. }
                        ) || name.as_str() != RECORD_FILE_NAME
                    })
                    .cloned()
                    .collect();
                if !names.is_empty() {
                    files_copy(
                        &files_directory(&self.setup.run, None, STARTING_RECORD_NUMBER),
                        &names,
                        &work_dir,
                    )?;
                    match &self.setup.package.judge.objective {
                        Objective::SingleDirection { .. } => {
                            let Some(measure) = seed.measure() else {
                                unreachable!(
                                    "valid single-direction starting record has a measure"
                                );
                            };
                            self.agents[index].task_hints.seeded_line = Some(format!(
                                "- Your working directory was seeded with the starting record files (measure: {measure})."
                            ));
                        }
                        Objective::ParetoFrontier { .. } => {
                            let Some(metrics) = seed.metrics() else {
                                unreachable!("valid pareto-frontier starting record has metrics");
                            };
                            let formatted = results::format_metrics(metrics);
                            self.agents[index].task_hints.seeded_line = Some(format!(
                                "- Your working directory was seeded with the starting record files ({formatted})."
                            ));
                        }
                        Objective::Catalog => {}
                    }
                }
            }
            return Ok(());
        }
        match &self.setup.package.judge.objective {
            Objective::SingleDirection {
                direction,
                min_delta,
            } => {
                if let Some(best) = results::record(&self.results, *direction, *min_delta) {
                    let Some(measure) = best.measure() else {
                        unreachable!(
                            "valid single-direction record {} has a measure",
                            best.number
                        );
                    };
                    let names: Vec<String> = best
                        .files
                        .iter()
                        .filter(|name| name.as_str() != RECORD_FILE_NAME)
                        .cloned()
                        .collect();
                    if !names.is_empty() {
                        files_copy(
                            &files_directory(&self.setup.run, best.agent, best.number),
                            &names,
                            &work_dir,
                        )?;
                        self.agents[index].task_hints.seeded_line = Some(format!(
                            "- Your working directory was seeded with the current record files (measure: {measure})."
                        ));
                    }
                }
            }
            Objective::ParetoFrontier { .. } => {
                let ordered = results::frontier_by_crowding(
                    &self.results,
                    &self.setup.package.judge.objective,
                );
                if !ordered.is_empty() {
                    let pick = ((agent as usize - 1) + (new_leg as usize - 1)) % ordered.len();
                    let chosen = ordered[pick];
                    let Some(metrics) = chosen.metrics() else {
                        unreachable!("valid frontier result {} has metrics", chosen.number);
                    };
                    let formatted = results::format_metrics(metrics);
                    files_copy(
                        &files_directory(&self.setup.run, chosen.agent, chosen.number),
                        &chosen.files,
                        &work_dir,
                    )?;
                    self.agents[index].task_hints.seeded_line = Some(format!(
                        "- Your working directory was seeded with the files of frontier entry {} ({formatted}).",
                        chosen.number
                    ));
                }
            }
            Objective::Catalog => {}
        }
        Ok(())
    }

    fn prepare_and_start_leg(&mut self, index: usize) -> Result<(), String> {
        let agent = self.agents[index].number;
        let leg = self.agents[index].current_leg;
        let want_stretch = self
            .setup
            .config
            .relay
            .as_ref()
            .is_some_and(|relay| relay.stretch_targets && (leg >= 2 || relay.hint_first_leg));
        if want_stretch
            && let Objective::SingleDirection {
                direction,
                min_delta,
            } = self.setup.package.judge.objective
        {
            let trajectory = if self.setup.config.isolated {
                referee::record_trajectory(
                    self.results
                        .iter()
                        .filter(|result| result.agent.is_none() || result.agent == Some(agent)),
                    direction,
                    min_delta,
                )
            } else {
                referee::record_trajectory(&self.results, direction, min_delta)
            };
            if !trajectory.is_empty() {
                self.setup
                    .session_refresh_with_hints(agent, &self.agents[index].task_hints)?;
                let tier = referee::select_stretch_tier(
                    agent,
                    leg,
                    self.setup.config.agents,
                    self.setup.config.isolated,
                    self.effective_stalls(index),
                );
                let endpoint = self.model_endpoint_for_referee(agent);
                let problem = self.setup.package.problem.clone();
                let handle = std::thread::spawn(move || {
                    referee::generate_stretch_target(
                        &endpoint,
                        &problem,
                        direction,
                        min_delta,
                        &trajectory,
                        tier,
                    )
                });
                self.agents[index].life = Life::PreparingLeg {
                    leg,
                    direction,
                    handle,
                };
                return Ok(());
            }
        }
        self.setup
            .session_refresh_with_hints(agent, &self.agents[index].task_hints)?;
        self.agent_start(index)
    }

    fn reset_agent_leg(&mut self, index: usize, reason: LegResetReason) -> Result<(), String> {
        self.reset_agent_leg_with_notice(index, reason, None)
    }

    fn reset_agent_leg_with_notice(
        &mut self,
        index: usize,
        reason: LegResetReason,
        initial_modify_notice: Option<&str>,
    ) -> Result<(), String> {
        let agent = self.agents[index].number;
        let old_leg = self.agents[index].current_leg;
        let Some(new_leg) = old_leg.checked_add(1) else {
            return Err("agent leg counter reached maximum value".to_owned());
        };
        self.agents[index].in_flight_referee = None;
        if let Life::Running(running) = std::mem::replace(&mut self.agents[index].life, Life::Ended)
        {
            stop_running_agent(self.setup.memory.as_ref(), agent, running)?;
        }
        self.agent_journal_read(index)?;
        self.spool_accept()?;
        reset_agent_spool_directory(&self.setup.run, agent)?;
        if !self.agents[index].leg_advanced_baton {
            if self.agents[index].leg_seed_baton_epoch == self.baton_advance_epoch {
                self.pool_consecutive_stalls = self.pool_consecutive_stalls.saturating_add(1);
            }
            self.agents[index].consecutive_stalls =
                self.agents[index].consecutive_stalls.saturating_add(1);
        }
        self.agents[index].leg_advanced_baton = false;
        self.agents[index].leg_resumed = false;
        let tokens = self.agents[index].journal.tokens();
        let prices = self.setup.effective_prices(agent).clone();
        let fallback_model = self.setup.effective_model(agent).to_owned();
        let session_dollars = self.agents[index]
            .spend_state
            .current_session_dollars(tokens, &prices, agent)?;
        let (active_model, active_prices) = match self.agents[index].spend_state.active_epoch() {
            Some(epoch) => (epoch.model.clone(), epoch.prices.clone()),
            None => (fallback_model.clone(), prices.clone()),
        };
        let session = session_directory(&self.setup.run, agent);
        write_session_leg(&self.setup.run, agent, old_leg)?;
        let trace_path = self
            .setup
            .run
            .join(TRACES_DIRECTORY_NAME)
            .join(format!("{agent}.jsonl"));
        let trace_offset = std::fs::metadata(&trace_path).map_or(0, |meta| meta.len());
        let new_epoch = AgentEpoch {
            agent,
            model: fallback_model,
            prices,
            tokens: TokenCounts::default(),
        };
        self.agents[index].current_leg = new_leg;
        self.agents[index].leg_submissions = 0;
        self.agents[index].leg_cap_warned = false;
        self.agents[index].latched_hard_cap = None;
        self.agents[index].leg_trace_start_offset = trace_offset;
        self.agents[index].leg_start_at = since_epoch().as_secs();
        self.agents[index].last_referee_ctx = 0;
        self.agents[index].last_referee_tool_calls = 0;
        self.agents[index].last_referee_at = Instant::now();
        self.agents[index].task_hints = LegTaskHints::default();
        self.agents[index].journal = AgentJournal::new(session.join(AGENT_JOURNAL_FILE_NAME));
        self.agents[index]
            .spend_state
            .apply_replaced(session_dollars, Some(&new_epoch), agent)?;
        self.agents[index].has_session = false;
        self.agents[index].restart_times.clear();
        self.agents[index].continue_streak = 0;
        self.agents[index].unhealthy_streak = 0;

        let mut event = json!({
            "event": EVENT_LEG_RESET,
            "agent": agent,
            "from_leg": old_leg,
            "leg": new_leg,
            "reason": reason.as_str(),
            "model": active_model,
            "prices": active_prices,
            "input_tokens": tokens.input_tokens,
            "cached_input_tokens": tokens.cached_input_tokens,
            "output_tokens": tokens.output_tokens,
            "dollars": session_dollars,
            "new_epoch": new_epoch,
            "trace_offset": trace_offset,
        });
        if let LegResetReason::Referee {
            plateau_score,
            diagnosis,
        } = &reason
        {
            event["plateau_score"] = json!(plateau_score);
            event["diagnosis"] = json!(diagnosis);
        }
        self.journal.event(event)?;
        retire_session_directory(&self.setup.run, agent)?;
        write_session_leg_unseeded(&self.setup.run, agent)?;

        self.setup.session_create_dirs(agent)?;
        self.seed_leg_workspace(index)?;
        self.setup
            .session_refresh_with_hints(agent, &self.agents[index].task_hints)?;
        write_session_leg(&self.setup.run, agent, new_leg)?;
        self.agents[index].has_session = true;
        if self.end_warned {
            let minutes_left = self
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs()
                .div_ceil(SECONDS_PER_MINUTE)
                .max(1);
            let warning =
                format!("{minutes_left} min remain in this part; keep your work concise.\n");
            inbox_put_to(&self.agents[index], EVENT_END_WARNING, &warning)?;
        }
        if let Some(notice) = initial_modify_notice {
            inbox_put_to(&self.agents[index], INBOX_MODIFY_KIND, notice)?;
        }
        self.prepare_and_start_leg(index)
    }

    fn relay_poll(&mut self) -> Result<Option<Reason>, String> {
        let Some(relay) = self.setup.config.relay.clone() else {
            return Ok(None);
        };
        let window_tokens = self.setup.config.context_window_tokens();
        for index in 0..self.agents.len() {
            let finished_ref = self.agents[index]
                .in_flight_referee
                .as_ref()
                .is_some_and(|inflight| inflight.handle.is_finished());
            if finished_ref {
                let Some(inflight) = self.agents[index].in_flight_referee.take() else {
                    unreachable!("checked in_flight_referee");
                };
                let number = self.agents[index].number;
                let outcome = inflight
                    .handle
                    .join()
                    .map_err(|_| format!("referee worker thread panicked for agent {number}"))?;
                self.agent_journal_read(index)?;
                let current_ctx = self.agents[index].journal.last_context_tokens();
                match outcome {
                    Ok(verdict) => {
                        let call_dollars = self.record_referee_tokens(number, verdict.usage)?;
                        self.journal.event(json!({
                            "event": EVENT_REFEREE_CHECK,
                            "agent": number,
                            "leg": inflight.leg,
                            "trigger": inflight.trigger.as_str(),
                            "decision": verdict.decision.as_str(),
                            "plateau_score": verdict.plateau_score,
                            "diagnosis": verdict.diagnosis,
                            "input_tokens": verdict.usage.input_tokens,
                            "cached_input_tokens": verdict.usage.cached_input_tokens,
                            "output_tokens": verdict.usage.output_tokens,
                            "referee_spend_dollars": call_dollars,
                        }))?;
                        if self.spend()? >= self.budget_dollars {
                            return Ok(Some(Reason::Budget));
                        }
                        if Instant::now() >= self.deadline {
                            return Ok(Some(Reason::Time));
                        }
                        if self.agents[index].current_leg != inflight.leg
                            || !self.agents[index].is_active()
                        {
                            continue;
                        }
                        self.spool_accept()?;
                        let should_reset = verdict.decision == RefereeDecision::Reset
                            && verdict.plateau_score >= relay.plateau_threshold
                            && !self.has_unsettled_submission(number, inflight.leg);
                        if should_reset {
                            self.reset_agent_leg(
                                index,
                                LegResetReason::Referee {
                                    plateau_score: verdict.plateau_score,
                                    diagnosis: verdict.diagnosis,
                                },
                            )?;
                            continue;
                        }
                        self.agents[index].last_referee_ctx =
                            current_ctx.max(inflight.ctx_at_trigger);
                        self.agents[index].last_referee_tool_calls = self.agents[index]
                            .journal
                            .tool_calls
                            .max(inflight.tool_calls_at_trigger);
                        self.agents[index].last_referee_at = Instant::now();
                        self.resume_after_referee_continue(index)?;
                    }
                    Err(RefereeError::UsageLimit(msg)) => {
                        if let Some(reason) = self.handle_usage_limit(index, Some(msg))? {
                            return Ok(Some(reason));
                        }
                        continue;
                    }
                    Err(RefereeError::Transient(_)) => {
                        if self.agents[index].current_leg == inflight.leg
                            && self.agents[index].is_active()
                        {
                            self.agents[index].last_referee_ctx =
                                current_ctx.max(inflight.ctx_at_trigger);
                            self.agents[index].last_referee_tool_calls = self.agents[index]
                                .journal
                                .tool_calls
                                .max(inflight.tool_calls_at_trigger);
                            self.agents[index].last_referee_at = Instant::now();
                            self.resume_after_referee_continue(index)?;
                        }
                    }
                }
            }

            if !self.agents[index].is_active()
                || matches!(self.agents[index].life, Life::PreparingLeg { .. })
            {
                continue;
            }

            if let Some(hard_reason) = self.poll_hard_leg_cap(index)? {
                self.reset_agent_leg(index, hard_reason)?;
                continue;
            }
            if self.agents[index].latched_hard_cap.is_some() {
                continue;
            }
            self.leg_cap_warn(index)?;

            let current_ctx = self.agents[index].journal.last_context_tokens();
            if current_ctx < self.agents[index].last_referee_ctx {
                self.agents[index].last_referee_ctx = current_ctx;
            }

            if !self.can_trigger_referee(index) {
                continue;
            }

            let growth_trigger = window_tokens.is_some_and(|window| {
                let step = (window / 20).max(1);
                current_ctx >= self.agents[index].last_referee_ctx.saturating_add(step)
            });
            if growth_trigger {
                self.spawn_referee_check(index, RefereeTrigger::ContextGrowth);
                continue;
            }

            let interval_elapsed = Instant::now()
                .saturating_duration_since(self.agents[index].last_referee_at)
                >= Duration::from_secs(relay.referee_interval_seconds);
            if interval_elapsed
                && self.agents[index].journal.tool_calls
                    > self.agents[index].last_referee_tool_calls
            {
                self.spawn_referee_check(index, RefereeTrigger::Interval);
            }
        }
        Ok(None)
    }

    fn supervise(&mut self) -> Result<Reason, String> {
        loop {
            self.control_poll()?;
            if self.interrupted.load(Ordering::Relaxed) {
                return Ok(Reason::Interrupted);
            }
            if let Some(reason) = self.agents_poll()? {
                return Ok(reason);
            }
            if self.spend()? >= self.budget_dollars {
                return Ok(Reason::Budget);
            }
            if Instant::now() >= self.deadline {
                return Ok(Reason::Time);
            }
            self.end_warn()?;
            self.spool_accept()?;
            if let Some(reason) = self.judge_step(DispatchBudget::Unlimited)? {
                return Ok(reason);
            }
            if let Some(reason) = self.relay_poll()? {
                return Ok(reason);
            }
            std::thread::sleep(POLL_PAUSE);
        }
    }

    fn finish(&mut self, mut reason: Reason) -> Result<(), String> {
        self.interrupted.store(false, Ordering::Relaxed);
        self.phase = if matches!(reason, Reason::JudgeUsageLimit { .. }) {
            Phase::Ending
        } else {
            Phase::DrainingJudges
        };
        self.control_poll()?;
        self.agents_end()?;
        self.spool_accept()?;
        if matches!(reason, Reason::JudgeUsageLimit { .. }) {
            self.judging_end()?;
        } else {
            let preflight_enabled = self.setup.package.judge.preflight.is_some();
            let mut drain_interrupted = false;
            loop {
                self.control_poll()?;
                if !drain_interrupted && self.interrupted.load(Ordering::Relaxed) {
                    drain_interrupted = true;
                    self.phase = Phase::Ending;
                    reason = Reason::Interrupted;
                }
                let dispatch = if drain_interrupted {
                    DispatchBudget::Paused
                } else {
                    DispatchBudget::Unlimited
                };
                if let Some(limit_reason) = self.judge_step(dispatch)? {
                    self.judging_end()?;
                    reason = limit_reason;
                    break;
                }
                let can_dispatch = if preflight_enabled {
                    (!drain_interrupted && !self.preflight_pending.is_empty())
                        || (!self.pending.is_empty()
                            && (!drain_interrupted || self.pending_blocks_in_flight()))
                } else {
                    !drain_interrupted && !self.pending.is_empty()
                };
                if self.preflighting.is_empty()
                    && self.judging.is_empty()
                    && self.ready.is_empty()
                    && self.rechecking.is_none()
                    && !can_dispatch
                {
                    break;
                }
                std::thread::sleep(POLL_PAUSE);
            }
            if !drain_interrupted && !matches!(reason, Reason::JudgeUsageLimit { .. }) {
                assert!(
                    self.preflight_pending.is_empty()
                        && self.preflighting.is_empty()
                        && self.pending.is_empty()
                        && self.judging.is_empty()
                        && self.ready.is_empty()
                        && self.rechecking.is_none(),
                    "all submissions settled before normal finish"
                );
            }
        }
        self.complete(reason)
    }

    fn drain(&mut self, max_submissions: Option<NonZeroUsize>) -> Result<(), String> {
        assert_eq!(
            self.phase,
            Phase::DrainingJudges,
            "drain starts in DrainingJudges phase"
        );
        let mut remaining = max_submissions.map(NonZeroUsize::get);
        let mut was_interrupted = false;
        let preflight_enabled = self.setup.package.judge.preflight.is_some();
        let reason = loop {
            self.control_poll()?;
            if !was_interrupted && self.interrupted.load(Ordering::Relaxed) {
                was_interrupted = true;
                self.phase = Phase::Ending;
            }
            let dispatch = if was_interrupted {
                DispatchBudget::Paused
            } else {
                match &mut remaining {
                    Some(left) => DispatchBudget::Capped(left),
                    None => DispatchBudget::Unlimited,
                }
            };
            if let Some(limit_reason) = self.judge_step(dispatch)? {
                self.judging_end()?;
                break limit_reason;
            }
            let can_dispatch = if preflight_enabled {
                (!was_interrupted && !self.preflight_pending.is_empty() && remaining != Some(0))
                    || (!self.pending.is_empty()
                        && (!was_interrupted || self.pending_blocks_in_flight()))
            } else {
                !was_interrupted && !self.pending.is_empty() && remaining != Some(0)
            };
            if self.preflighting.is_empty()
                && self.judging.is_empty()
                && self.ready.is_empty()
                && self.rechecking.is_none()
                && !can_dispatch
            {
                if was_interrupted {
                    break Reason::Interrupted;
                }
                if self.preflight_pending.is_empty() && self.pending.is_empty() {
                    break Reason::Drained;
                }
                assert!(
                    remaining == Some(0),
                    "unjudged submissions remain only when max_submissions was reached"
                );
                break Reason::DrainLimit;
            }
            std::thread::sleep(POLL_PAUSE);
        };
        self.complete(reason)
    }

    fn complete(&mut self, reason: Reason) -> Result<(), String> {
        self.phase = Phase::Ending;
        spool::clear_work_directory(&self.setup.run)?;
        remove_dir_all_safe(&self.setup.run.join(BATON_STAGING_NAME))?;
        let spend = self.spend()?;
        let mut event = json!({
            "event": EVENT_END,
            "reason": reason.name(),
            "spend_dollars": spend,
        });
        match &reason {
            Reason::UsageLimit {
                agent,
                output_last_line,
            } => {
                event["agent"] = json!(agent);
                event["output_last_line"] = json!(output_last_line);
            }
            Reason::JudgeUsageLimit {
                submission,
                output_last_line,
            } => {
                event["submission"] = json!(submission);
                event["output_last_line"] = json!(output_last_line);
            }
            Reason::Time
            | Reason::Budget
            | Reason::Interrupted
            | Reason::AgentsEnded
            | Reason::AgentsFinished
            | Reason::Drained
            | Reason::DrainLimit => {}
        }
        self.journal.event(event)?;
        self.control_poll()?;
        self.control = None;
        println!("smenos: the run ended: {}", reason.name());
        Ok(())
    }
}

#[derive(Serialize)]
struct RecordBatonMeta {
    id: u64,
    measure: f64,
}

#[derive(Serialize)]
struct FrontierBatonEntry<'a> {
    id: u64,
    metrics: &'a BTreeMap<String, f64>,
}

#[derive(Serialize)]
struct CatalogBatonEntry<'a> {
    id: u64,
    dedup_key: &'a str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    tags: &'a BTreeMap<String, String>,
}

fn sync_record_baton(run: &Path, best: Option<&Judged>) -> Result<(), String> {
    let record_dir = run.join(RECORD_DIRECTORY_NAME);
    directory_create(&record_dir)?;
    let staging = run.join(BATON_STAGING_NAME);
    remove_dir_all_safe(&staging)?;
    let failed = |error| format!("cannot update {}: {error}", record_dir.display());
    let Some(best) = best else {
        for entry in std::fs::read_dir(&record_dir).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            remove_dir_all_safe(&entry.path())?;
        }
        return Ok(());
    };
    assert!(
        !best.files.iter().any(|name| name == RECORD_FILE_NAME),
        "single-direction winning files cannot collide with {RECORD_FILE_NAME}"
    );
    let Some(measure) = best.measure() else {
        unreachable!("the record is valid");
    };
    let kept = files_directory(run, best.agent, best.number);
    files_copy(&kept, &best.files, &staging)?;
    let meta = RecordBatonMeta {
        id: best.number,
        measure,
    };
    let Ok(mut meta_bytes) = serde_json::to_vec_pretty(&meta) else {
        unreachable!("record baton metadata serializes");
    };
    meta_bytes.push(b'\n');
    std::fs::write(staging.join(RECORD_FILE_NAME), &meta_bytes).map_err(failed)?;
    for name in &best.files {
        std::fs::rename(staging.join(name), record_dir.join(name)).map_err(failed)?;
    }
    std::fs::rename(
        staging.join(RECORD_FILE_NAME),
        record_dir.join(RECORD_FILE_NAME),
    )
    .map_err(failed)?;
    for entry in std::fs::read_dir(&record_dir).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let file_name = entry.file_name();
        if file_name != RECORD_FILE_NAME
            && !best.files.iter().any(|name| file_name == name.as_str())
        {
            remove_dir_all_safe(&entry.path())?;
        }
    }
    remove_dir_all_safe(&staging)
}

fn sync_entry_dir_baton(
    run: &Path,
    baton_dir_name: &str,
    meta_file_name: &str,
    meta_bytes: &[u8],
    entries: &[&Judged],
) -> Result<(), String> {
    let baton_dir = run.join(baton_dir_name);
    directory_create(&baton_dir)?;
    let staging = run.join(BATON_STAGING_NAME);
    remove_dir_all_safe(&staging)?;
    directory_create(&staging)?;
    let failed = |error| format!("cannot update {}: {error}", baton_dir.display());
    let mut active_ids: HashSet<String> = HashSet::with_capacity(entries.len());
    for entry in entries {
        let id_str = entry.number.to_string();
        active_ids.insert(id_str.clone());
        let target_entry_dir = baton_dir.join(&id_str);
        if !target_entry_dir.is_dir() {
            remove_dir_all_safe(&target_entry_dir)?;
            let staged_entry_dir = staging.join(&id_str);
            let kept = files_directory(run, entry.agent, entry.number);
            files_copy(&kept, &entry.files, &staged_entry_dir)?;
            std::fs::rename(&staged_entry_dir, &target_entry_dir).map_err(failed)?;
        }
    }
    let staged_meta = staging.join(meta_file_name);
    std::fs::write(&staged_meta, meta_bytes).map_err(failed)?;
    std::fs::rename(&staged_meta, baton_dir.join(meta_file_name)).map_err(failed)?;
    for dir_entry in std::fs::read_dir(&baton_dir).map_err(failed)? {
        let dir_entry = dir_entry.map_err(failed)?;
        let name = dir_entry.file_name();
        if name != meta_file_name && !name.to_str().is_some_and(|text| active_ids.contains(text)) {
            remove_dir_all_safe(&dir_entry.path())?;
        }
    }
    remove_dir_all_safe(&staging)
}

fn sync_frontier_baton(run: &Path, entries: &[&Judged]) -> Result<(), String> {
    let meta: Vec<FrontierBatonEntry<'_>> = entries
        .iter()
        .map(|entry| {
            let Some(metrics) = entry.metrics() else {
                unreachable!("frontier entry {} has metrics", entry.number);
            };
            FrontierBatonEntry {
                id: entry.number,
                metrics,
            }
        })
        .collect();
    let Ok(mut meta_bytes) = serde_json::to_vec_pretty(&meta) else {
        unreachable!("frontier baton metadata serializes");
    };
    meta_bytes.push(b'\n');
    sync_entry_dir_baton(
        run,
        FRONTIER_DIRECTORY_NAME,
        FRONTIER_FILE_NAME,
        &meta_bytes,
        entries,
    )
}

fn sync_catalog_baton(run: &Path, entries: &[&Judged]) -> Result<(), String> {
    let meta: Vec<CatalogBatonEntry<'_>> = entries
        .iter()
        .map(|entry| {
            let Some((dedup_key, tags)) = entry.finding() else {
                unreachable!("catalog entry {} has finding", entry.number);
            };
            CatalogBatonEntry {
                id: entry.number,
                dedup_key,
                tags,
            }
        })
        .collect();
    let Ok(mut meta_bytes) = serde_json::to_vec_pretty(&meta) else {
        unreachable!("catalog baton metadata serializes");
    };
    meta_bytes.push(b'\n');
    sync_entry_dir_baton(
        run,
        CATALOG_DIRECTORY_NAME,
        CATALOG_FILE_NAME,
        &meta_bytes,
        entries,
    )
}

fn reset_agent_spool_directory(run: &Path, agent: u32) -> Result<(), String> {
    let submit_root = run.join(SUBMIT_DIRECTORY_NAME);
    if std::fs::symlink_metadata(&submit_root).is_ok() {
        ensure_owner_rwx_io(&submit_root)
            .map_err(|error| format!("cannot prepare {}: {error}", submit_root.display()))?;
        let agent_spool = spool::directory(run, agent);
        remove_untrusted_dir(&submit_root, &agent_spool, CleanupMode::Stopped)?;
        directory_create(&agent_spool)?;
    }
    Ok(())
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.agents_end();
        let _ = self.judging_end();
    }
}

fn split_flag(arg: &str) -> Option<(&str, Option<&str>)> {
    if !arg.starts_with("--") || arg == "--" {
        return None;
    }
    match arg.split_once('=') {
        Some((flag, value)) => Some((flag, Some(value))),
        None => Some((arg, None)),
    }
}

fn take_flag_value<'a>(
    flag: &str,
    inline: Option<&'a str>,
    args: &'a [String],
    index: &mut usize,
) -> Result<&'a str, String> {
    if let Some(value) = inline {
        if value.is_empty() {
            return Err(format!("{flag} requires a value"));
        }
        return Ok(value);
    }
    let Some(value) = args.get(*index) else {
        return Err(format!("{flag} requires a value"));
    };
    *index += 1;
    Ok(value.as_str())
}

fn parse_positive_f64(flag: &str, raw: &str) -> Result<f64, String> {
    let value: f64 = raw
        .parse()
        .map_err(|_| format!("{flag} is {raw:?}; give a finite number above zero"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("{flag} is {raw}; give a finite number above zero"));
    }
    Ok(value)
}

fn parse_positive_u32(flag: &str, raw: &str) -> Result<u32, String> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{flag} is {raw:?}; give an integer of at least 1"));
    }
    let value: u32 = raw
        .parse()
        .map_err(|_| format!("{flag} is {raw:?}; give an integer of at least 1"))?;
    if value == 0 {
        return Err(format!("{flag} is {raw}; give an integer of at least 1"));
    }
    Ok(value)
}

fn parse_positive_usize(flag: &str, raw: &str) -> Result<NonZeroUsize, String> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{flag} is {raw:?}; give an integer of at least 1"));
    }
    let value: usize = raw
        .parse()
        .map_err(|_| format!("{flag} is {raw:?}; give an integer of at least 1"))?;
    NonZeroUsize::new(value)
        .ok_or_else(|| format!("{flag} is {raw}; give an integer of at least 1"))
}

pub fn parse_drain_args(arguments: &[String]) -> Result<Option<NonZeroUsize>, String> {
    let mut max_submissions: Option<NonZeroUsize> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!("unexpected argument {arg:?}; use `{DRAIN_USAGE}`"));
        };
        match flag {
            "--max-submissions" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if max_submissions.is_some() {
                    return Err("--max-submissions was given more than once".to_owned());
                }
                max_submissions = Some(parse_positive_usize("--max-submissions", raw)?);
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{DRAIN_USAGE}`"));
            }
        }
    }
    Ok(max_submissions)
}

fn not_active_error(run: &Path) -> String {
    format!(
        "run {} is not active; edit {} and run `smenos continue` instead",
        run.display(),
        run.join(CONFIG_FILE_NAME).display()
    )
}

fn control_send(run: &Path, request: &ControlRequest) -> Result<ControlReply, String> {
    let socket_path = run.join(CONTROL_SOCKET_FILE_NAME);
    match std::fs::symlink_metadata(&socket_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "{} is a symlink; refusing to connect",
                socket_path.display()
            ));
        }
        Ok(metadata) if metadata.file_type().is_socket() => {}
        Ok(_) => {
            return Err(format!("{} is not a Unix socket", socket_path.display()));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return Err(not_active_error(run));
        }
        Err(error) => {
            return Err(format!("cannot inspect {}: {error}", socket_path.display()));
        }
    }
    let run_dir =
        File::open(run).map_err(|error| format!("cannot open {}: {error}", run.display()))?;
    let connect_path = control_socket_access_path(&run_dir, &socket_path);
    let mut stream = UnixStream::connect(&connect_path).map_err(|error| match error.kind() {
        ErrorKind::NotFound | ErrorKind::ConnectionRefused => not_active_error(run),
        _ => format!("cannot connect to {}: {error}", socket_path.display()),
    })?;
    drop(run_dir);
    stream
        .set_read_timeout(Some(CONTROL_CLIENT_IO_TIMEOUT))
        .map_err(|error| format!("cannot set control read timeout: {error}"))?;
    stream
        .set_write_timeout(Some(CONTROL_CLIENT_IO_TIMEOUT))
        .map_err(|error| format!("cannot set control write timeout: {error}"))?;
    let Ok(mut payload) = serde_json::to_string(request) else {
        unreachable!("control request serializes");
    };
    if payload.len() > CONTROL_REQUEST_BYTES_MAX {
        return Err(format!(
            "control request exceeds {CONTROL_REQUEST_BYTES_MAX} bytes; shorten --message or other arguments"
        ));
    }
    payload.push('\n');
    stream
        .write_all(payload.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|error| format!("cannot send control request: {error}"))?;
    let reply_bytes = control_read_line_capped(
        &mut stream,
        CONTROL_RESPONSE_BYTES_MAX,
        CONTROL_CLIENT_IO_TIMEOUT,
    )?;
    serde_json::from_slice(&reply_bytes)
        .map_err(|error| format!("invalid control reply from supervisor: {error}"))
}

fn parse_agent_number(agent: &str) -> Result<u32, String> {
    let number: u32 = agent.parse().map_err(|_| {
        format!("{agent:?} is not an agent's number; give one that `smenos status` lists")
    })?;
    if number == 0 {
        return Err(
            "\"0\" is not an agent's number; agent numbers start at 1 (see `smenos status`)"
                .to_owned(),
        );
    }
    Ok(number)
}

fn parse_prices_flag(raw: &str) -> Result<Prices, String> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 3 {
        return Err(format!(
            "--prices expects three comma-separated numbers <input,cached_input,output>, got {raw:?}"
        ));
    }
    let parse_one = |label: &str, value: &str| -> Result<f64, String> {
        let parsed: f64 = value.trim().parse().map_err(|_| {
            format!(
                "--prices {label} value {value:?} is not a number; give dollars per million tokens"
            )
        })?;
        Ok(parsed)
    };
    let prices = Prices {
        input: parse_one("input", parts[0])?,
        cached_input: parse_one("cached_input", parts[1])?,
        output: parse_one("output", parts[2])?,
    };
    prices_check(&prices, None)?;
    Ok(prices)
}

fn normalize_cli_path(raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("--brief is blank; give a readable UTF-8 brief file".to_owned());
    }
    let path = PathBuf::from(raw);
    let joined = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|error| format!("cannot read working directory: {error}"))?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

struct AgentUpdateFlags {
    role: Option<String>,
    brief: Option<BriefUpdate>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    prices: Option<Prices>,
    account: Option<String>,
    message: Option<String>,
    restart: bool,
}

impl AgentUpdateFlags {
    fn is_empty(&self) -> bool {
        self.role.is_none()
            && self.brief.is_none()
            && self.model.is_none()
            && self.reasoning_effort.is_none()
            && self.prices.is_none()
            && self.account.is_none()
            && self.message.is_none()
            && !self.restart
    }
}

fn parse_agent_update_flags(
    arguments: &[String],
    allow_restart: bool,
    allow_account: bool,
    usage: &str,
) -> Result<AgentUpdateFlags, String> {
    let mut role: Option<String> = None;
    let mut brief: Option<BriefUpdate> = None;
    let mut model: Option<String> = None;
    let mut reasoning_effort: Option<String> = None;
    let mut prices: Option<Prices> = None;
    let mut account: Option<String> = None;
    let mut message: Option<String> = None;
    let mut restart = false;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!("unexpected argument {arg:?}; use `{usage}`"));
        };
        match flag {
            "--role" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if role.is_some() {
                    return Err("--role was given more than once".to_owned());
                }
                role = Some(raw.to_owned());
            }
            "--brief" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                match &brief {
                    Some(BriefUpdate::Set(_)) => {
                        return Err("--brief was given more than once".to_owned());
                    }
                    Some(BriefUpdate::Clear) => {
                        return Err(
                            "cannot combine --brief and --no-brief; pass --brief <file> to set a role brief or --no-brief to clear it"
                                .to_owned(),
                        );
                    }
                    None => {
                        brief = Some(BriefUpdate::Set(normalize_cli_path(raw)?));
                    }
                }
            }
            "--no-brief" => {
                if inline.is_some() {
                    return Err("--no-brief does not take a value".to_owned());
                }
                match &brief {
                    Some(BriefUpdate::Clear) => {
                        return Err("--no-brief was given more than once".to_owned());
                    }
                    Some(BriefUpdate::Set(_)) => {
                        return Err(
                            "cannot combine --brief and --no-brief; pass --brief <file> to set a role brief or --no-brief to clear it"
                                .to_owned(),
                        );
                    }
                    None => {
                        brief = Some(BriefUpdate::Clear);
                    }
                }
            }
            "--model" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if model.is_some() {
                    return Err("--model was given more than once".to_owned());
                }
                model = Some(raw.to_owned());
            }
            "--reasoning-effort" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if reasoning_effort.is_some() {
                    return Err("--reasoning-effort was given more than once".to_owned());
                }
                reasoning_effort = Some(raw.to_owned());
            }
            "--prices" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if prices.is_some() {
                    return Err("--prices was given more than once".to_owned());
                }
                prices = Some(parse_prices_flag(raw)?);
            }
            "--account" if allow_account => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if account.is_some() {
                    return Err("--account was given more than once".to_owned());
                }
                validate_account_name(raw)?;
                account = Some(raw.to_owned());
            }
            "--message" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if message.is_some() {
                    return Err("--message was given more than once".to_owned());
                }
                message = Some(raw.to_owned());
            }
            "--restart" if allow_restart => {
                if inline.is_some() {
                    return Err("--restart does not take a value".to_owned());
                }
                if restart {
                    return Err("--restart was given more than once".to_owned());
                }
                restart = true;
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{usage}`"));
            }
        }
    }
    Ok(AgentUpdateFlags {
        role,
        brief,
        model,
        reasoning_effort,
        prices,
        account,
        message,
        restart,
    })
}

fn canonicalize_run_arg(run: &Path) -> Result<PathBuf, String> {
    let raw = run
        .to_str()
        .ok_or_else(|| format!("run directory {} is not valid UTF-8", run.display()))?;
    let resolved = resolve_cli_path(raw, "run directory")?;
    resolved.canonicalize().map_err(|error| {
        format!(
            "cannot use the run directory {}: {error}",
            resolved.display()
        )
    })
}

pub fn stop(run_raw: &str, arguments: &[String]) -> Result<(), String> {
    if let Some(extra) = arguments.first() {
        return Err(format!("unexpected argument {extra:?}; use `{STOP_USAGE}`"));
    }
    let resolved = resolve_cli_path(run_raw, "run directory")?;
    let run = resolved.canonicalize().map_err(|error| {
        format!(
            "cannot use the run directory {}: {error}",
            resolved.display()
        )
    })?;
    match control_send(&run, &ControlRequest::Stop)? {
        ControlReply::Stopped => {
            println!("smenos: stopping run {}", run.display());
            Ok(())
        }
        ControlReply::Error { error } => Err(error),
        _ => Err("unexpected control reply from supervisor".to_owned()),
    }
}

pub fn extend(run: &Path, arguments: &[String]) -> Result<(), String> {
    let mut add_minutes: Option<f64> = None;
    let mut budget_dollars: Option<f64> = None;
    let mut judge_concurrency: Option<u32> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!("unexpected argument {arg:?}; use `{EXTEND_USAGE}`"));
        };
        match flag {
            "--add-minutes" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if add_minutes.is_some() {
                    return Err("--add-minutes was given more than once".to_owned());
                }
                let value = parse_positive_f64("--add-minutes", raw)?;
                let delta = validate_add_minutes(value)?;
                if Instant::now().checked_add(delta).is_none()
                    || since_epoch().checked_add(delta).is_none()
                {
                    return Err(format!(
                        "--add-minutes is {value}, which is too large to time; give fewer minutes"
                    ));
                }
                add_minutes = Some(value);
            }
            "--budget-dollars" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if budget_dollars.is_some() {
                    return Err("--budget-dollars was given more than once".to_owned());
                }
                budget_dollars = Some(parse_positive_f64("--budget-dollars", raw)?);
            }
            "--judge-concurrency" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if judge_concurrency.is_some() {
                    return Err("--judge-concurrency was given more than once".to_owned());
                }
                judge_concurrency = Some(parse_positive_u32("--judge-concurrency", raw)?);
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{EXTEND_USAGE}`"));
            }
        }
    }
    if add_minutes.is_none() && budget_dollars.is_none() && judge_concurrency.is_none() {
        return Err(format!(
            "give at least one of --add-minutes <minutes>, --budget-dollars <dollars> or --judge-concurrency <n>; use `{EXTEND_USAGE}`"
        ));
    }
    let run = canonicalize_run_arg(run)?;
    let request = ControlRequest::Extend {
        add_minutes,
        budget_dollars,
        judge_concurrency,
    };
    match control_send(&run, &request)? {
        ControlReply::Ok {
            ends_at: _,
            remaining_minutes,
            part_minutes,
            budget_dollars,
            judge_concurrency,
        } => {
            println!(
                "smenos: extended current part to {part_minutes:.1} min ({remaining_minutes:.1} min remaining), budget ${budget_dollars:.2}, judge_concurrency {judge_concurrency}; applies to the current part only (update {CONFIG_FILE_NAME} before a later `smenos continue`)"
            );
            Ok(())
        }
        ControlReply::Error { error } => Err(error),
        _ => Err("unexpected control reply from supervisor".to_owned()),
    }
}

pub fn modify(run: &Path, agent: &str, arguments: &[String]) -> Result<(), String> {
    let number = parse_agent_number(agent)?;
    let flags = parse_agent_update_flags(arguments, true, false, MODIFY_USAGE)?;
    if flags.is_empty() {
        return Err(format!(
            "give at least one of --brief, --no-brief, --role, --model, --reasoning-effort, --prices, --message or --restart; use `{MODIFY_USAGE}`"
        ));
    }
    let model_without_prices = flags.model.is_some() && flags.prices.is_none();
    let run = canonicalize_run_arg(run)?;
    let (brief, no_brief) = BriefUpdate::into_wire(flags.brief);
    let request = ControlRequest::Modify {
        agent: number,
        role: flags.role,
        brief,
        no_brief,
        model: flags.model,
        reasoning_effort: flags.reasoning_effort,
        prices: flags.prices,
        message: flags.message,
        restart: flags.restart,
    };
    match control_send(&run, &request)? {
        ControlReply::AgentModified {
            agent,
            role,
            model,
            prices,
            task_changed,
            restarted,
        } => {
            let role_label = role.as_deref().unwrap_or("-");
            let action = if restarted {
                "restarted in place"
            } else {
                "updated in place"
            };
            let price_note = if model_without_prices {
                format!(
                    "; kept prices ({},{},{}) — pass --prices to reprice",
                    prices.input, prices.cached_input, prices.output
                )
            } else {
                String::new()
            };
            println!(
                "smenos: agent {agent} {action} (role {role_label}, model {model}, task_changed {task_changed}{price_note}); applies to the current part only (update {CONFIG_FILE_NAME} before a later `smenos continue`)"
            );
            Ok(())
        }
        ControlReply::Error { error } => Err(error),
        _ => Err("unexpected control reply from supervisor".to_owned()),
    }
}

pub fn replace(run: &Path, agent: &str, arguments: &[String]) -> Result<(), String> {
    let number = parse_agent_number(agent)?;
    let flags = parse_agent_update_flags(arguments, false, true, REPLACE_USAGE)?;
    let run = canonicalize_run_arg(run)?;
    let lock_file =
        File::open(&run).map_err(|error| format!("cannot open {}: {error}", run.display()))?;
    match lock_file.try_lock() {
        Ok(()) => {
            if !flags.is_empty() {
                return Err(format!(
                    "live replace options require a running swarm; edit {}, run `smenos replace {} {number}` without options, and run `smenos continue`",
                    run.join(CONFIG_FILE_NAME).display(),
                    run.display()
                ));
            }
            let _lock = lock_file;
            let config = Config::read(&run)?;
            let events = status::events(&run)?;
            let mut journal = journal_append(&run)?;
            let prior_replaces = events
                .iter()
                .filter(|event| {
                    (event.event == EVENT_AGENT_REPLACED || event.event == EVENT_LEG_RESET)
                        && event.agent == Some(number)
                })
                .count() as u64;
            let Some(old_leg) = prior_replaces.checked_add(1) else {
                return Err("agent leg counter reached maximum value".to_owned());
            };
            let Some(new_leg) = old_leg.checked_add(1) else {
                return Err("agent leg counter reached maximum value".to_owned());
            };
            sweep_run_quarantines(&run)?;
            if let Some(dir_leg) = read_session_leg(&run, number)?
                && dir_leg != old_leg
            {
                retire_session_directory(&run, number)?;
                reset_agent_spool_directory(&run, number)?;
                write_session_leg_unseeded(&run, number)?;
            }
            let session = session_directory(&run, number);
            let session_meta = match std::fs::symlink_metadata(&session) {
                Ok(meta) => meta,
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    return Err(format!(
                        "agent {number} has no session in {}: it was replaced already or the run never had it; `smenos status` lists the agents",
                        run.display()
                    ));
                }
                Err(error) => {
                    return Err(format!("cannot inspect {}: {error}", session.display()));
                }
            };
            if session_meta.file_type().is_symlink() {
                return Err(format!(
                    "{} is a symlink; session directory must be a directory",
                    session.display()
                ));
            }
            if !session_meta.file_type().is_dir() {
                return Err(format!(
                    "{} is not a directory; session directory must be a directory",
                    session.display()
                ));
            }
            let fallback_prices = if number >= 1 && number <= config.agents {
                config.prices_for_agent(number)
            } else {
                &config.prices
            };
            let fallback_model = if number >= 1 && number <= config.agents {
                config.model_for_agent(number)
            } else {
                &config.model
            };
            let mut agent_journal = AgentJournal::new(session.join(AGENT_JOURNAL_FILE_NAME));
            agent_journal.read()?;
            let tokens = agent_journal.tokens();
            let spend_state = agent_spend_state(&run, &events, number)?;
            let session_dollars =
                spend_state.current_session_dollars(tokens, fallback_prices, number)?;
            let (active_model, active_prices) = match spend_state.active_epoch() {
                Some(epoch) => (epoch.model.clone(), epoch.prices.clone()),
                None => (fallback_model.to_owned(), fallback_prices.clone()),
            };
            reset_agent_spool_directory(&run, number)?;
            write_session_leg(&run, number, old_leg)?;
            journal.event(json!({
                "event": EVENT_AGENT_REPLACED,
                "agent": number,
                "leg": new_leg,
                "model": active_model,
                "prices": active_prices,
                "input_tokens": tokens.input_tokens,
                "cached_input_tokens": tokens.cached_input_tokens,
                "output_tokens": tokens.output_tokens,
                "dollars": session_dollars,
            }))?;
            retire_session_directory(&run, number)?;
            write_session_leg_unseeded(&run, number)?;
            println!(
                "smenos: removed the session of agent {number} ({}); the agent starts fresh at the next `smenos continue`",
                session.display()
            );
            Ok(())
        }
        Err(TryLockError::WouldBlock) => {
            drop(lock_file);
            let model_without_prices = flags.model.is_some() && flags.prices.is_none();
            let auth_file = match flags.account.as_deref() {
                Some(account) => Some(resolve_account_auth_file(account)?),
                None => None,
            };
            let (brief, no_brief) = BriefUpdate::into_wire(flags.brief);
            let request = ControlRequest::Replace {
                agent: number,
                role: flags.role,
                brief,
                no_brief,
                model: flags.model,
                reasoning_effort: flags.reasoning_effort,
                prices: flags.prices,
                account: flags.account,
                auth_file,
                message: flags.message,
            };
            match control_send(&run, &request)? {
                ControlReply::AgentReplaced {
                    agent,
                    role,
                    model,
                    prices,
                } => {
                    let role_label = role.as_deref().unwrap_or("-");
                    let price_note = if model_without_prices {
                        format!(
                            "; kept prices ({},{},{}) — pass --prices to reprice",
                            prices.input, prices.cached_input, prices.output
                        )
                    } else {
                        String::new()
                    };
                    println!(
                        "smenos: replaced agent {agent} live (role {role_label}, model {model}{price_note}); applies to the current part only (update {CONFIG_FILE_NAME} before a later `smenos continue`)"
                    );
                    Ok(())
                }
                ControlReply::Error { error } => Err(error),
                _ => Err("unexpected control reply from supervisor".to_owned()),
            }
        }
        Err(TryLockError::Error(error)) => Err(format!("cannot lock {}: {error}", run.display())),
    }
}

fn check_account_auth_exists(
    auth_file: &Path,
    account: Option<&str>,
    provider: Provider,
) -> Result<(), String> {
    if let Some(account) = account
        && std::fs::symlink_metadata(auth_file).is_err()
    {
        return Err(format!(
            "account {account:?} has no login file at {}; run `{}` or set auth_file in {CONFIG_FILE_NAME}",
            auth_file.display(),
            login_command_hint(provider, account)
        ));
    }
    Ok(())
}

pub fn run(run: &Path, part: Part) -> Result<(), String> {
    let is_drain = matches!(part, Part::Drain { .. });
    let run = canonicalize_run_arg(run)?;
    let lock = lock(&run, "watch it with `smenos status`")?;
    let journal_path = run.join(JOURNAL_FILE_NAME);
    if part == Part::First && journal_path.exists() {
        return Err(format!(
            "{} already ran; continue it with `smenos continue`, or start a new run in a new directory",
            run.display()
        ));
    }
    let journal = match part {
        Part::First => None,
        Part::Next | Part::Drain { .. } => Some(journal_append(&run)?),
    };
    let mut config = Config::read(&run)?;
    let prior = match part {
        Part::First => None,
        Part::Next | Part::Drain { .. } => Some(prior(&run, &config, is_drain)?),
    };
    let part_number = match &prior {
        None => 1,
        Some(prior) => {
            let Some(next) = prior.start_count.checked_add(1) else {
                unreachable!("part counter does not overflow");
            };
            next
        }
    };
    snapshot::check_target(&run, part_number)?;
    let package = Package::read(&config.package)?;
    if paths_overlap(&run, &package.directory) {
        return Err(format!(
            "the run directory {} and the package directory {} overlap; place the run directory outside the package directory",
            run.display(),
            package.directory.display()
        ));
    }
    if config
        .relay
        .as_ref()
        .is_some_and(|relay| relay.stretch_targets)
        && !matches!(package.judge.objective, Objective::SingleDirection { .. })
    {
        return Err(
            "relay.stretch_targets: true is only supported when judge.json objective.kind is \"single-direction\"; set relay.stretch_targets to false or use a single-direction package"
                .to_owned(),
        );
    }
    package.judge.check_concurrency(config.judge_concurrency)?;
    if let Some(prior) = &prior {
        results::check_objective(&prior.results, &package.judge.objective)?;
    }
    let operating_principle = if is_drain {
        None
    } else {
        config.operating_principle_read()?
    };
    let roles = if is_drain { None } else { config.roles_read()? };
    let (prompt, launch) = if !is_drain {
        let prompt = match &config.agent_prompt {
            Some(path) => text_read(path)?,
            None => {
                assert!(
                    !DEFAULT_AGENT_PROMPT.trim().is_empty(),
                    "built-in agent prompt must not be empty"
                );
                DEFAULT_AGENT_PROMPT.to_owned()
            }
        };
        let launch = match &config.agent_program {
            Some(path) => {
                let canonical = path.canonicalize().map_err(|error| {
                    format!("cannot use agent_program {}: {error}", path.display())
                })?;
                AgentLaunch::Custom(canonical)
            }
            None => AgentLaunch::BuiltIn,
        };
        (Some(prompt), Some(launch))
    } else {
        (None, None)
    };
    if config.judge_proxy.is_some() && package.judge.sandbox != SandboxMode::Bwrap {
        return Err(
            "judge_proxy requires judge sandbox \"bwrap\" in judge.json; set sandbox to \"bwrap\" in judge.json or remove judge_proxy"
                .to_owned(),
        );
    }
    let needs_agent_bwrap = !is_drain && config.sandbox == SandboxMode::Bwrap;
    let bwrap = if needs_agent_bwrap || package.judge.needs_bwrap() {
        Some(Bwrap::find()?)
    } else {
        None
    };
    if let Some(bwrap) = &bwrap {
        if run.starts_with(PACKAGE_INSIDE) {
            return Err(format!(
                "{} is inside {PACKAGE_INSIDE}, which bwrap mounts for the problem package; move the run directory outside {PACKAGE_INSIDE}, or set sandbox to \"none\"",
                run.display()
            ));
        }
        if bwrap.is_system_or_tmp(&run) {
            return Err(format!(
                "{} is inside /tmp or a system directory, which bwrap mounts itself; move the run directory, or set sandbox to \"none\"",
                run.display()
            ));
        }
    }
    let agent_bwrap = needs_agent_bwrap.then_some(bwrap.as_ref()).flatten();
    if let Some(agent_bwrap) = agent_bwrap {
        if agent_bwrap.overlaps_system(&package.directory) {
            return Err(format!(
                "package {} overlaps a system directory that bwrap mounts read-only, which would expose judge files at their host path; move the package directory outside system directories, or set sandbox to \"none\"",
                package.directory.display()
            ));
        }
        if let Some(AgentLaunch::Custom(program)) = &launch
            && program.starts_with(PACKAGE_INSIDE)
        {
            return Err(format!(
                "agent_program {} is inside {PACKAGE_INSIDE}, which bwrap mounts for the problem package; move agent_program outside {PACKAGE_INSIDE}, or set sandbox to \"none\"",
                program.display()
            ));
        }
        package_binds_for_agent(&package.directory)?;
    }
    let mut auth_dirs: Vec<PathBuf> = Vec::new();
    let push_auth_dirs = |dirs: &mut Vec<PathBuf>, auth_path: &Path| {
        if let Some(parent) = auth_path.parent() {
            dirs.push(parent.to_path_buf());
        }
        if let Ok(resolved) = auth_path.canonicalize()
            && let Some(parent) = resolved.parent()
        {
            dirs.push(parent.to_path_buf());
        }
    };
    let top_provider = config.provider.unwrap_or_default();
    if !is_drain {
        let top_needed_by_any_slot = match &config.roles {
            None => true,
            Some(roles) => roles.iter().any(|role| role.auth_file.is_none()),
        };
        if top_needed_by_any_slot || config.auth_account.is_none() {
            check_account_auth_exists(
                &config.auth_file,
                config.auth_account.as_deref(),
                top_provider,
            )?;
            let canonical =
                canonicalize_auth_file(&config.auth_file, &run, &package.directory, agent_bwrap)?;
            push_auth_dirs(&mut auth_dirs, &canonical);
            config.auth_file = canonical;
        }
        if let Some(roles) = &mut config.roles {
            for role in roles {
                let role_provider = role.provider.unwrap_or(top_provider);
                if let Some(auth_file) = &role.auth_file {
                    check_account_auth_exists(
                        auth_file,
                        role.auth_account.as_deref(),
                        role_provider,
                    )?;
                    let canonical =
                        canonicalize_auth_file(auth_file, &run, &package.directory, agent_bwrap)?;
                    push_auth_dirs(&mut auth_dirs, &canonical);
                    role.auth_file = Some(canonical);
                }
            }
        }
    }
    if let Some(judge_proxy) = &mut config.judge_proxy {
        assert!(
            !judge_proxy.is_empty(),
            "validated judge_proxy has at least one endpoint"
        );
        assert!(bwrap.is_some(), "judge_proxy requires bwrap to be probed");
        for (name, endpoint) in judge_proxy.iter_mut() {
            check_account_auth_exists(
                &endpoint.auth_file,
                endpoint.auth_account.as_deref(),
                endpoint.provider,
            )
            .map_err(|error| format!("judge_proxy.{name}: {error}"))?;
            let canonical = canonicalize_auth_file(
                &endpoint.auth_file,
                &run,
                &package.directory,
                bwrap.as_ref(),
            )
            .map_err(|error| format!("judge_proxy.{name}: {error}"))?;
            push_auth_dirs(&mut auth_dirs, &canonical);
            endpoint.auth_file = canonical;
        }
    }
    if !is_drain && let Some(roles) = &config.roles {
        for role in roles {
            if let Some(brief) = &role.brief {
                let canonical = brief.canonicalize().map_err(|error| {
                    format!(
                        "cannot resolve brief {} of role \"{}\": {error}",
                        brief.display(),
                        role.name
                    )
                })?;
                for auth_dir in &auth_dirs {
                    if paths_overlap(brief, auth_dir) || paths_overlap(&canonical, auth_dir) {
                        return Err(format!(
                            "brief {} of role \"{}\" overlaps a protected credential directory {}; place role briefs outside credential directories",
                            brief.display(),
                            role.name,
                            auth_dir.display()
                        ));
                    }
                }
            }
        }
    }
    let executable = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|error| format!("cannot find this program: {error}"))?;
    if needs_agent_bwrap && executable.starts_with(PACKAGE_INSIDE) {
        return Err(format!(
            "smenos executable {} is inside {PACKAGE_INSIDE}, which bwrap mounts for the problem package; move smenos outside {PACKAGE_INSIDE}, or set sandbox to \"none\"",
            executable.display()
        ));
    }
    let memory = match (is_drain, config.agent_memory_bytes) {
        (true, _) | (false, None) => None,
        (false, Some(bytes)) => Some(MemoryLimit::probe(
            bytes,
            "agent_memory_bytes",
            OomPolicy::Continue,
        )?),
    };
    let judge_memory = MemoryLimit::probe(
        package.judge.memory_bytes,
        "judge.memory_bytes",
        OomPolicy::Kill,
    )?;
    let preflight_memory = match &package.judge.preflight {
        Some(preflight) => Some(MemoryLimit::probe(
            preflight.memory_bytes,
            "judge.preflight.memory_bytes",
            OomPolicy::Kill,
        )?),
        None => None,
    };
    let recheck_memory = match &package.judge.recheck {
        Some(recheck) => Some(MemoryLimit::probe(
            recheck.memory_bytes,
            "judge.recheck.memory_bytes",
            OomPolicy::Kill,
        )?),
        None => None,
    };
    let prior_events: &[status::Event] =
        prior.as_ref().map_or(&[], |prior| prior.events.as_slice());
    if !is_drain {
        let expected_legs: Vec<u64> = (0..config.agents as usize)
            .map(|idx| prior.as_ref().map_or(1, |prior| prior.current_legs[idx]))
            .collect();
        sweep_agents_directory(&run, &expected_legs)?;
    }
    let mut agents = Vec::with_capacity(config.agents as usize);
    let mut agent_epochs = Vec::with_capacity(config.agents as usize);
    let prior_referee_spent = prior.as_ref().map_or(0.0, |prior| prior.referee_spent);
    let mut spent = prior_referee_spent;
    let boot_at = since_epoch().as_secs();
    let boot_instant = Instant::now();
    for number in 1..=config.agents {
        let current_leg = prior
            .as_ref()
            .map_or(1, |prior| prior.current_legs[number as usize - 1]);
        let session_matches_leg = session_matches_expected_leg(&run, number, current_leg)?;
        let session = session_directory(&run, number);
        let mut journal = AgentJournal::new(session.join(AGENT_JOURNAL_FILE_NAME));
        if matches!(part, Part::Next | Part::Drain { .. }) && session_matches_leg {
            journal.read()?;
        }
        let fallback_prices = config.prices_for_agent(number);
        let mut spend_state = agent_spend_state(&run, prior_events, number)?;
        let tokens = journal.tokens();
        let agent_spent = spend_state.total_dollars(tokens, fallback_prices, number)?;
        spent = add_finite_dollars(spent, agent_spent, "total run spend")?;
        let (epoch_model, epoch_prices) = if is_drain {
            match spend_state.active_epoch() {
                Some(active) => (active.model.clone(), active.prices.clone()),
                None => (
                    config.model_for_agent(number).to_owned(),
                    fallback_prices.clone(),
                ),
            }
        } else {
            (
                config.model_for_agent(number).to_owned(),
                fallback_prices.clone(),
            )
        };
        let epoch = AgentEpoch {
            agent: number,
            model: epoch_model,
            prices: epoch_prices,
            tokens,
        };
        spend_state.apply_start_epoch(&epoch)?;
        agent_epochs.push(epoch);
        let fresh = part == Part::First || !session_matches_leg || !session.is_dir();
        let has_session = if is_drain { !fresh } else { true };
        let credential = (!is_drain).then(|| agent_credential(&config, number));
        let leg_submissions = prior
            .as_ref()
            .map_or(0, |prior| prior.leg_submissions[number as usize - 1]);
        let consecutive_stalls = prior
            .as_ref()
            .map_or(0, |prior| prior.consecutive_stalls[number as usize - 1]);
        let leg_advanced_baton = prior
            .as_ref()
            .is_some_and(|prior| prior.leg_advanced_batons[number as usize - 1]);
        let leg_seed_baton_epoch = if fresh {
            prior.as_ref().map_or(0, |prior| prior.baton_advance_epoch)
        } else {
            prior
                .as_ref()
                .map_or(0, |prior| prior.leg_seed_baton_epochs[number as usize - 1])
        };
        let leg_resumed = !fresh;
        let initial_ctx = journal.last_context_tokens();
        if !fresh && !is_drain {
            sweep_inbox_atomic_temp_files(&session);
        }
        let prior_leg_warning = if !fresh && !is_drain {
            prior
                .as_ref()
                .and_then(|prior| prior.leg_cap_warnings[number as usize - 1].clone())
        } else {
            None
        };
        let leg_cap_warned = prior_leg_warning.is_some();
        if !fresh && !is_drain {
            reconcile_leg_cap_warning_inbox(
                &run,
                number,
                current_leg,
                &session,
                prior_leg_warning.as_ref().map(|(r, p)| (r.as_str(), *p)),
            )?;
        }
        let trace_path = run
            .join(TRACES_DIRECTORY_NAME)
            .join(format!("{number}.jsonl"));
        let leg_trace_start_offset = if fresh {
            std::fs::metadata(&trace_path).map_or(0, |meta| meta.len())
        } else {
            prior
                .as_ref()
                .map_or(0, |prior| prior.leg_trace_offsets[number as usize - 1])
        };
        let task_hints = if fresh || is_drain {
            LegTaskHints::default()
        } else {
            read_existing_task_hints(&session)?
        };
        let initial_tools = journal.tool_calls;
        agents.push((
            Agent {
                number,
                current_leg,
                leg_submissions,
                consecutive_stalls,
                leg_advanced_baton,
                leg_seed_baton_epoch,
                leg_resumed,
                leg_cap_warned,
                latched_hard_cap: None,
                leg_trace_start_offset,
                leg_start_at: boot_at,
                last_referee_ctx: initial_ctx,
                last_referee_tool_calls: initial_tools,
                last_referee_at: boot_instant,
                in_flight_referee: None,
                task_hints,
                credential,
                journal,
                spend_state,
                session,
                has_session,
                starts: prior
                    .as_ref()
                    .map_or(0, |prior| prior.starts[number as usize - 1]),
                restart_times: VecDeque::new(),
                continue_streak: 0,
                unhealthy_streak: 0,
                life: Life::Ended,
            },
            fresh,
        ));
    }
    if part == Part::Next && spent >= config.budget_dollars {
        return Err(format!(
            "the run has spent ${spent:.2} and budget_dollars is {}; raise budget_dollars in {} to continue",
            config.budget_dollars,
            run.join(CONFIG_FILE_NAME).display()
        ));
    }
    let judge = run.join(JUDGE_DIRECTORY_NAME);
    remove_dir_all_safe(&judge)?;
    if matches!(part, Part::Next | Part::Drain { .. }) {
        spool::clear_work_directory(&run)?;
    }
    let mut directories = vec![
        run.join(JUDGE_DIRECTORY_NAME),
        author_directory(&run, None),
        run.join(package.judge.objective.baton_directory_name()),
    ];
    if !is_drain {
        directories.push(run.join(BIN_DIRECTORY_NAME));
        directories.push(run.join(TRACES_DIRECTORY_NAME));
        directories.push(spool::work_directory(&run));
    }
    for agent in 1..=config.agents {
        directories.push(author_directory(&run, Some(agent)));
    }
    for directory in &directories {
        directory_create(directory)?;
    }
    if !is_drain {
        spool::directories_create(&run, config.agents)?;
        for name in [SUBMIT_COMMAND, RETRACT_COMMAND, RESULTS_COMMAND] {
            link(&run, &executable, name)?;
        }
    }
    let start_agent_proxies = !is_drain && config.sandbox == SandboxMode::Bwrap;
    let proxy = if start_agent_proxies || config.judge_proxy.is_some() {
        let judge_timeout = package.judge.time_limit_seconds.max(
            package
                .judge
                .recheck
                .as_ref()
                .map_or(0, |recheck| recheck.time_limit_seconds),
        );
        Some(Proxy::start(&config, judge_timeout, start_agent_proxies)?)
    } else {
        None
    };
    let setup = Setup {
        run,
        config,
        package,
        prompt,
        operating_principle,
        slot_roles: roles,
        slot_overrides: vec![SlotOverride::default(); agents.len()],
        auth_dirs,
        bwrap,
        proxy,
        memory,
        judge_memory,
        preflight_memory,
        recheck_memory,
        executable,
        launch,
    };
    let starting = match (&setup.package.record, part) {
        (Some(files), Part::First) => {
            let kept = files_directory(&setup.run, None, STARTING_RECORD_NUMBER);
            files_copy(&setup.package.record_directory(), files, &kept)?;
            let runtime = setup.judge_runtime();
            let preflight_rejection = if setup.package.judge.preflight.is_some() {
                match Preflighting::start(
                    &setup.run,
                    &setup.package,
                    STARTING_RECORD_NUMBER,
                    &kept,
                    files,
                    &runtime,
                )?
                .wait(&runtime)?
                {
                    PreflightOutcome::Passed => None,
                    PreflightOutcome::Rejected(judgment) => Some(judgment),
                }
            } else {
                None
            };
            let judgment = match preflight_rejection {
                Some(judgment) => judgment,
                None => match Judging::start(
                    &setup.run,
                    &setup.package,
                    STARTING_RECORD_NUMBER,
                    &kept,
                    files,
                    false,
                    &runtime,
                )?
                .wait(&runtime)?
                {
                    Outcome::Judged(judgment) => judgment,
                    Outcome::UsageLimit(Some(line)) => {
                        return Err(format!(
                            "the judge reached its usage limit on the package's starting record ({line}); try again later"
                        ));
                    }
                    Outcome::UsageLimit(None) => {
                        return Err(
                            "the judge reached its usage limit on the package's starting record; try again later"
                                .to_owned(),
                        );
                    }
                },
            };
            let judgment = settled(
                &[],
                STARTING_RECORD_NUMBER,
                None,
                setup.config.isolated,
                judgment,
            );
            if let Verdict::Invalid {
                failure_reason,
                notes,
            } = &judgment.verdict
            {
                return Err(format!(
                    "the judge does not accept the package's starting record ({notes}); fix {} or remove it (failure_reason: {})",
                    setup.package.record_directory().display(),
                    failure_reason.as_str()
                ));
            }
            Some((files.clone(), judgment))
        }
        (Some(_), Part::Next | Part::Drain { .. }) | (None, _) => None,
    };
    let mut notices: Vec<Option<String>> = Vec::new();
    if !is_drain {
        notices.reserve(agents.len());
        for (agent, fresh) in &agents {
            let notice = if *fresh {
                write_session_leg_unseeded(&setup.run, agent.number)?;
                setup.session_create_with_hints(agent.number, &agent.task_hints)?;
                if setup.config.relay.is_none() {
                    write_session_leg(&setup.run, agent.number, agent.current_leg)?;
                }
                None
            } else if setup.session_refresh_with_hints(agent.number, &agent.task_hints)? {
                write_session_leg(&setup.run, agent.number, agent.current_leg)?;
                Some(continue_notice_with_prefix(
                    &setup.config,
                    INBOX_CONTINUES_TASK_CHANGED,
                ))
            } else {
                write_session_leg(&setup.run, agent.number, agent.current_leg)?;
                Some(continue_notice(&setup.config, INBOX_CONTINUES))
            };
            setup.command(agent.number, None)?;
            notices.push(notice);
        }
    }
    let now_secs = since_epoch().as_secs();
    let control = ControlSocket::bind(&setup.run, &lock)?;
    let start_epoch = since_epoch();
    let part_start_at = start_epoch.as_secs();
    let (snapshot_mode, snapshot_max_submissions) = match part {
        Part::First => (SnapshotMode::Run, None),
        Part::Next => (SnapshotMode::Continue, None),
        Part::Drain { max_submissions } => {
            (SnapshotMode::Drain, max_submissions.map(NonZeroUsize::get))
        }
    };
    let role_brief_refs: Option<Vec<Option<&[u8]>>> = setup.slot_roles.as_ref().map(|entries| {
        entries
            .iter()
            .map(|slot| slot.brief.as_deref().map(str::as_bytes))
            .collect()
    });
    let part_assets = PartAssets {
        problem: setup.package.problem.as_bytes(),
        judge_json: &setup.package.judge_json,
        agent_prompt: setup.prompt.as_deref().map(str::as_bytes),
        operating_principle: setup.operating_principle.as_deref().map(str::as_bytes),
        role_briefs: role_brief_refs,
    };
    snapshot::write(
        &setup.run,
        part_number,
        part_start_at,
        snapshot_mode,
        snapshot_max_submissions,
        &setup.config,
        &setup.package,
        &part_assets,
    )?;
    let journal = match journal {
        Some(journal) => journal,
        None => Journal {
            file: OpenOptions::new()
                .create_new(true)
                .append(true)
                .open(&journal_path)
                .map_err(|error| format!("cannot create {}: {error}", journal_path.display()))?,
        },
    };
    let initial_standing = match setup.package.judge.objective {
        Objective::SingleDirection { .. } => Standing::SingleDirection(None),
        Objective::ParetoFrontier { .. } => Standing::ParetoFrontier(Vec::new()),
        Objective::Catalog => Standing::Catalog(Vec::new()),
    };
    let (deadline, ends_at, phase) = match part {
        Part::First | Part::Next => {
            let duration = setup.config.duration();
            (
                Instant::now() + duration,
                start_epoch + duration,
                Phase::Running,
            )
        }
        Part::Drain { .. } => (Instant::now(), start_epoch, Phase::DrainingJudges),
    };
    let budget_dollars = setup.config.budget_dollars;
    let judge_concurrency = setup.config.judge_concurrency;
    assert!(
        judge_concurrency > 0,
        "validated judge_concurrency is at least one"
    );
    let initial_pool_stalls = prior
        .as_ref()
        .map_or(0, |prior| prior.pool_consecutive_stalls);
    let initial_baton_epoch = prior.as_ref().map_or(0, |prior| prior.baton_advance_epoch);
    let mut supervisor = Supervisor {
        setup,
        journal,
        agents: Vec::new(),
        results: Vec::new(),
        standing: initial_standing,
        submissions: STARTING_RECORD_NUMBER,
        preflight_pending: VecDeque::new(),
        preflighting: Vec::new(),
        pending: BTreeMap::new(),
        judging: Vec::new(),
        ready: BTreeMap::new(),
        rechecking: None,
        commit_version: 0,
        result_commit_versions: BTreeMap::new(),
        withdrawal_commit_versions: Vec::new(),
        usage_limited: Vec::new(),
        referee_spent: prior_referee_spent,
        pool_consecutive_stalls: initial_pool_stalls,
        baton_advance_epoch: initial_baton_epoch,
        budget_dollars,
        judge_concurrency,
        part_start_at,
        deadline,
        ends_at,
        end_warned: false,
        phase,
        interrupted: Supervisor::spawn_interrupt_watcher(),
        control: Some(control),
        _lock: lock,
    };
    if let Some(prior) = prior.as_ref().filter(|prior| !prior.ended) {
        supervisor.journal.event_at(
            json!({
                "event": EVENT_END,
                "reason": Reason::Interrupted.name(),
                "spend_dollars": spent,
            }),
            prior.last_event_at.unwrap_or(now_secs),
        )?;
    }
    let start_agents = if is_drain {
        prior
            .as_ref()
            .map_or(supervisor.setup.config.agents, |prior| prior.agents)
    } else {
        supervisor.setup.config.agents
    };
    let start_epochs = if is_drain {
        &agent_epochs[..start_agents as usize]
    } else {
        &agent_epochs[..]
    };
    let mut start = json!({
        "event": EVENT_START,
        "part": part_number,
        "ends_at": supervisor.ends_at.as_secs(),
        "budget_dollars": supervisor.budget_dollars,
        "agents": start_agents,
        "isolated": supervisor.setup.config.isolated,
        "sandbox": supervisor.setup.config.sandbox,
        "agent_epochs": start_epochs,
    });
    let start_roles = if is_drain {
        prior
            .as_ref()
            .and_then(|prior| prior.effective_roles.clone())
    } else {
        supervisor.setup.config.role_names()
    };
    if let Some(names) = start_roles {
        start["roles"] = json!(names);
    }
    if let Part::Drain { max_submissions } = part {
        start["drain"] = json!(true);
        if let Some(limit) = max_submissions {
            start["max_submissions"] = json!(limit.get());
        }
    }
    supervisor.journal.event_at(start, part_start_at)?;
    if let Some((files, judgment)) = starting {
        supervisor.result_add(STARTING_RECORD_NUMBER, None, files, judgment)?;
    }
    let mut fresh_flags = Vec::with_capacity(agents.len());
    for (agent, fresh) in agents {
        supervisor.agents.push(agent);
        fresh_flags.push(fresh);
    }
    if let Some(prior) = prior {
        supervisor.results = prior.results;
        supervisor.standing = match supervisor.setup.package.judge.objective {
            Objective::SingleDirection { .. } => Standing::SingleDirection(prior.record),
            Objective::ParetoFrontier { .. } => Standing::ParetoFrontier(prior.frontier),
            Objective::Catalog => Standing::Catalog(prior.catalog),
        };
        supervisor.submissions = prior.submissions;
        for accepted in prior.unjudged {
            supervisor.enqueue_accepted(accepted);
        }
        supervisor.standing_refresh()?;
        for (agent, notice) in supervisor.agents.iter_mut().zip(notices) {
            if let Some(text) = notice {
                inbox_deliver(agent, INBOX_PART_KIND, &text)?;
            }
        }
    }
    supervisor.sync_baton_disk()?;
    match part {
        Part::First | Part::Next => {
            for (index, fresh) in fresh_flags.into_iter().enumerate() {
                if fresh && supervisor.setup.config.relay.is_some() {
                    supervisor.seed_leg_workspace(index)?;
                    supervisor.setup.session_refresh_with_hints(
                        supervisor.agents[index].number,
                        &supervisor.agents[index].task_hints,
                    )?;
                    write_session_leg(
                        &supervisor.setup.run,
                        supervisor.agents[index].number,
                        supervisor.agents[index].current_leg,
                    )?;
                    supervisor.prepare_and_start_leg(index)?;
                } else if let Some(hard_reason) = supervisor.pending_hard_leg_cap_reason(index)? {
                    supervisor.reset_agent_leg(index, hard_reason)?;
                } else {
                    if supervisor.setup.config.relay.is_some() {
                        supervisor.leg_cap_warn(index)?;
                    }
                    supervisor.agent_start(index)?;
                }
            }
            let reason = supervisor.supervise()?;
            supervisor.finish(reason)
        }
        Part::Drain { max_submissions } => supervisor.drain(max_submissions),
    }
}

#[cfg(test)]
fn reached_budget_cap_for_test(leg_dollars: f64, leg_budget_dollars: f64) -> bool {
    reached_budget_cap(leg_dollars, leg_budget_dollars)
}

fn reached_budget_cap(leg_dollars: f64, leg_budget_dollars: f64) -> bool {
    if !leg_dollars.is_finite()
        || !leg_budget_dollars.is_finite()
        || leg_budget_dollars <= 0.0
        || leg_dollars < 0.0
    {
        return false;
    }
    let tolerance = leg_budget_dollars.max(leg_dollars) * (16.0 * f64::EPSILON);
    leg_dollars + tolerance >= leg_budget_dollars
}

#[cfg(test)]
fn reached_budget_percent_for_test(
    leg_dollars: f64,
    leg_budget_dollars: f64,
    min_pct: u8,
) -> Option<u64> {
    reached_budget_percent(leg_dollars, leg_budget_dollars, min_pct)
}

fn reached_budget_percent(leg_dollars: f64, leg_budget_dollars: f64, min_pct: u8) -> Option<u64> {
    assert!(
        (1..=99).contains(&min_pct),
        "warning threshold percentage must be in 1..=99"
    );
    if !leg_dollars.is_finite()
        || !leg_budget_dollars.is_finite()
        || leg_budget_dollars <= 0.0
        || leg_dollars < 0.0
        || reached_budget_cap(leg_dollars, leg_budget_dollars)
    {
        return None;
    }
    let scaled = leg_dollars * 100.0;
    if !scaled.is_finite() {
        return None;
    }
    for pct in (min_pct..=99).rev() {
        let target = leg_budget_dollars * f64::from(pct);
        let tolerance = target * (16.0 * f64::EPSILON);
        if scaled + tolerance >= target {
            return Some(u64::from(pct));
        }
    }
    None
}

fn reached_context_percent(last_ctx: u64, window: u64, min_pct: u8) -> Option<u64> {
    assert!(
        (1..=99).contains(&min_pct),
        "warning threshold percentage must be in 1..=99"
    );
    if window == 0 || last_ctx >= window {
        return None;
    }
    let scaled = u128::from(last_ctx).saturating_mul(100);
    let threshold = u128::from(window).saturating_mul(u128::from(min_pct));
    if scaled >= threshold {
        Some((scaled / u128::from(window)).min(99) as u64)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CredentialIdentity, reached_budget_cap_for_test, reached_budget_percent_for_test,
        reached_context_percent, resolve_auth_file_identity, select_usage_limit, shares_credential,
    };
    use crate::config::Provider;
    use std::path::PathBuf;

    #[test]
    fn warning_percent_helpers_handle_ieee754_boundaries_and_u64_max_without_narrowing() {
        assert_eq!(reached_budget_percent_for_test(0.952, 1.12, 85), Some(85));
        assert_eq!(reached_budget_percent_for_test(0.9519, 1.12, 85), None);
        assert_eq!(reached_budget_percent_for_test(0.119, 0.14, 85), Some(85));
        assert_eq!(reached_budget_percent_for_test(0.118999, 0.14, 85), None);
        assert_eq!(reached_budget_percent_for_test(1.12, 1.12, 85), None);
        assert_eq!(reached_budget_percent_for_test(1.20, 1.12, 85), None);

        let exact_50k = (50_000.0 * 9.2) / 1_000_000.0;
        let below_50k = (49_999.0 * 9.2) / 1_000_000.0;
        let above_50k = (50_001.0 * 9.2) / 1_000_000.0;
        assert!(exact_50k < 0.46, "reproduces IEEE-754 underflow below 0.46");
        assert!(reached_budget_cap_for_test(exact_50k, 0.46));
        assert_eq!(reached_budget_percent_for_test(exact_50k, 0.46, 85), None);
        assert!(!reached_budget_cap_for_test(below_50k, 0.46));
        assert_eq!(
            reached_budget_percent_for_test(below_50k, 0.46, 85),
            Some(99)
        );
        assert!(reached_budget_cap_for_test(above_50k, 0.46));
        assert_eq!(reached_budget_percent_for_test(above_50k, 0.46, 85), None);

        let two_epoch_exact = (700_000.0 * 1.0) / 1_000_000.0 + (100_000.0 * 1.0) / 1_000_000.0;
        let two_epoch_below = (700_000.0 * 1.0) / 1_000_000.0 + (99_999.0 * 1.0) / 1_000_000.0;
        let two_epoch_above = (700_000.0 * 1.0) / 1_000_000.0 + (100_001.0 * 1.0) / 1_000_000.0;
        assert!(
            two_epoch_exact < 0.80,
            "reproduces IEEE-754 underflow below 0.80"
        );
        assert!(reached_budget_cap_for_test(two_epoch_exact, 0.80));
        assert_eq!(
            reached_budget_percent_for_test(two_epoch_exact, 0.80, 85),
            None
        );
        assert!(!reached_budget_cap_for_test(two_epoch_below, 0.80));
        assert_eq!(
            reached_budget_percent_for_test(two_epoch_below, 0.80, 85),
            Some(99)
        );
        assert!(reached_budget_cap_for_test(two_epoch_above, 0.80));
        assert_eq!(
            reached_budget_percent_for_test(two_epoch_above, 0.80, 85),
            None
        );

        assert_eq!(reached_context_percent(8_500, 10_000, 85), Some(85));
        assert_eq!(reached_context_percent(8_499, 10_000, 85), None);
        assert_eq!(reached_context_percent(10_000, 10_000, 85), None);
        assert_eq!(reached_context_percent(1_u64 << 62, 1, 85), None);
        let exact_u64_85 = ((u128::from(u64::MAX) * 85).div_ceil(100)) as u64;
        assert_eq!(
            reached_context_percent(exact_u64_85, u64::MAX, 85),
            Some(85)
        );
        assert_eq!(
            reached_context_percent(exact_u64_85 - 1, u64::MAX, 85),
            None
        );
    }

    #[test]
    fn select_usage_limit_keeps_lowest_submission_number() {
        let mut limit = None;
        select_usage_limit(&mut limit, 5, Some("fifth".to_owned()));
        select_usage_limit(&mut limit, 2, Some("second".to_owned()));
        select_usage_limit(&mut limit, 4, Some("fourth".to_owned()));
        assert_eq!(limit, Some((2, Some("second".to_owned()))));
    }

    #[test]
    fn shares_credential_never_groups_none_and_matches_exact_identity() {
        let openai_a = CredentialIdentity {
            provider: Provider::OpenAiResponses,
            auth_file: PathBuf::from("/creds/a.json"),
        };
        let openai_a_same = CredentialIdentity {
            provider: Provider::OpenAiResponses,
            auth_file: PathBuf::from("/creds/a.json"),
        };
        let openai_b = CredentialIdentity {
            provider: Provider::OpenAiResponses,
            auth_file: PathBuf::from("/creds/b.json"),
        };
        let anthropic_a = CredentialIdentity {
            provider: Provider::Anthropic,
            auth_file: PathBuf::from("/creds/a.json"),
        };
        assert!(!shares_credential(None, None));
        assert!(!shares_credential(Some(&openai_a), None));
        assert!(!shares_credential(None, Some(&openai_a)));
        assert!(shares_credential(Some(&openai_a), Some(&openai_a_same)));
        assert!(!shares_credential(Some(&openai_a), Some(&openai_b)));
        assert!(!shares_credential(Some(&openai_a), Some(&anthropic_a)));
    }

    #[test]
    fn resolve_auth_file_identity_falls_back_when_missing() {
        let missing = PathBuf::from("/nonexistent-smenos-test-path/auth.json");
        assert_eq!(resolve_auth_file_identity(&missing), missing);
    }
}
