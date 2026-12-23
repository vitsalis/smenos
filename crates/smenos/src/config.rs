use crate::auth::{
    default_account_for_provider, home_dir, resolve_account_auth_file, validate_account_name,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

pub const CONFIG_FILE_NAME: &str = "config.json";
pub const JOURNAL_FILE_NAME: &str = "journal.jsonl";
pub const CONTROL_SOCKET_FILE_NAME: &str = "control.sock";
pub const BIN_DIRECTORY_NAME: &str = "bin";
pub const AGENTS_DIRECTORY_NAME: &str = "agents";
pub const SUBMIT_DIRECTORY_NAME: &str = "submit";
pub const SUBMIT_WORK_DIRECTORY_NAME: &str = "submit-work";
pub const RESULTS_DIRECTORY_NAME: &str = "results";
pub const RECORD_DIRECTORY_NAME: &str = "record";
pub const FRONTIER_DIRECTORY_NAME: &str = "frontier";
pub const CATALOG_DIRECTORY_NAME: &str = "catalog";
pub const RECORD_FILE_NAME: &str = "record.json";
pub const FRONTIER_FILE_NAME: &str = "frontier.json";
pub const CATALOG_FILE_NAME: &str = "catalog.json";
pub const JUDGE_DIRECTORY_NAME: &str = "judge";
pub const PARTS_DIRECTORY_NAME: &str = "parts";
pub const SUBMIT_COMMAND: &str = "submit";
pub const RETRACT_COMMAND: &str = "retract";
pub const RESULTS_COMMAND: &str = "results";
pub const RUN_VARIABLE: &str = "SMENOS_RUN";
pub const AGENT_VARIABLE: &str = "SMENOS_AGENT";
pub const SUBMISSION_VARIABLE: &str = "SMENOS_SUBMISSION";
pub const PACKAGE_VARIABLE: &str = "PACKAGE";
pub const PREFLIGHT_VARIABLE: &str = "SMENOS_PREFLIGHT";
pub const RESULTS_VARIABLE: &str = "SMENOS_RESULTS";
pub const PROXY_SOCKET_VARIABLE: &str = "SMENOS_PROXY_SOCKET";
pub const PROXY_SOCKETS_VARIABLE: &str = "SMENOS_PROXY_SOCKETS";
pub const PROXY_SOCKET_PREFIX: &str = "SMENOS_PROXY_SOCKET_";
pub const DEFAULT_JUDGE_PROXY_ENDPOINT: &str = "default";
pub const JUDGMENT_VARIABLE: &str = "SMENOS_JUDGMENT";
pub const COMMIT_DELTA_VARIABLE: &str = "SMENOS_COMMIT_DELTA";
const JUDGE_PROXY_NAME_MAX_LEN: usize = 64;
pub const PROBLEM_FILE_NAME: &str = "problem.md";
pub const JUDGE_FILE_NAME: &str = "judge.json";
const SECONDS_PER_MINUTE: f64 = 60.0;
const DEFAULT_REASONING_EFFORT: &str = "high";
const DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS: u64 = 32_768;
const DEFAULT_RESTARTS_MAX: u32 = 3;
const DEFAULT_RESTART_WINDOW_MINUTES: f64 = 60.0;
const DEFAULT_CONTINUE_MINUTES_MIN: f64 = 2.0;
const DEFAULT_CONTINUE_WAIT_SECONDS: u64 = 10;
const DEFAULT_MAX_PENDING_PER_AGENT: usize = 1;
const DEFAULT_JUDGE_CONCURRENCY: u32 = 1;
const DEFAULT_PLATEAU_THRESHOLD: u8 = 80;
const DEFAULT_MIN_TOOL_CALLS: u64 = 8;
const DEFAULT_REFEREE_INTERVAL_SECONDS: u64 = 720;
const DEFAULT_REFEREE_REASONING_EFFORT: &str = "medium";
const DEFAULT_AGENT_PASSTHROUGH_VALUES: [(&str, u64); 8] = [
    ("bash_timeout_seconds", 120),
    ("bash_timeout_seconds_max", 300),
    ("bash_output_bytes_max", 40_000),
    ("context_window_tokens", 272_000),
    ("model_call_seconds_max", 900),
    ("retries", 3),
    ("retry_wait_seconds", 10),
    ("refusals_max", 3),
];
const AGENT_KEYS_SET: [&str; 9] = [
    "model",
    "reasoning_effort",
    "workdir",
    "auth_file",
    "provider",
    "api_base",
    "auth_base",
    "max_output_tokens",
    "proxy_socket",
];
const AGENT_PASSTHROUGH_KEYS: [&str; 8] = [
    "bash_timeout_seconds",
    "bash_timeout_seconds_max",
    "bash_output_bytes_max",
    "context_window_tokens",
    "model_call_seconds_max",
    "retries",
    "retry_wait_seconds",
    "refusals_max",
];

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum Provider {
    #[default]
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    #[serde(rename = "anthropic")]
    Anthropic,
    #[serde(rename = "openrouter")]
    OpenRouter,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Provider::OpenAiResponses => "openai-responses",
            Provider::Anthropic => "anthropic",
            Provider::OpenRouter => "openrouter",
        }
    }

    pub fn default_api_base(self) -> &'static str {
        match self {
            Provider::OpenAiResponses => "https://api.openai.com/v1",
            Provider::Anthropic => "https://api.anthropic.com/v1",
            Provider::OpenRouter => "https://openrouter.ai/api/v1",
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    Bwrap,
    None,
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Higher,
    Lower,
}

#[derive(Clone, PartialEq)]
pub enum Objective {
    SingleDirection {
        direction: Direction,
        min_delta: Option<f64>,
    },
    ParetoFrontier {
        metrics: BTreeMap<String, Direction>,
        epsilon: BTreeMap<String, f64>,
        max_entries: Option<usize>,
    },
    Catalog,
}

impl Objective {
    pub fn baton_directory_name(&self) -> &'static str {
        match self {
            Objective::SingleDirection { .. } => RECORD_DIRECTORY_NAME,
            Objective::ParetoFrontier { .. } => FRONTIER_DIRECTORY_NAME,
            Objective::Catalog => CATALOG_DIRECTORY_NAME,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Prices {
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeRunner<'a> {
    pub provider: Provider,
    pub configured_provider: Option<Provider>,
    pub model: &'a str,
    pub reasoning_effort: &'a str,
    pub api_base: &'a str,
    pub auth_base: Option<&'a str>,
    pub auth_file: &'a Path,
    pub max_output_tokens: Option<u64>,
    pub allow_host_network: bool,
}

#[derive(Clone)]
pub struct RoleSlot {
    pub name: String,
    pub brief: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRole {
    name: String,
    count: u32,
    #[serde(default)]
    brief: Option<PathBuf>,
    #[serde(default)]
    provider: Option<Provider>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    auth_base: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    auth_file: Option<PathBuf>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
    #[serde(default)]
    prices: Option<Prices>,
    #[serde(default)]
    allow_host_network: Option<bool>,
}

#[derive(Clone)]
pub struct Role {
    pub name: String,
    pub count: u32,
    pub brief: Option<PathBuf>,
    pub provider: Option<Provider>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub api_base: Option<String>,
    pub auth_base: Option<String>,
    pub auth_account: Option<String>,
    pub auth_file: Option<PathBuf>,
    pub max_output_tokens: Option<u64>,
    pub prices: Option<Prices>,
    pub allow_host_network: Option<bool>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawJudgeProxy {
    #[serde(default)]
    provider: Provider,
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    auth_base: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    auth_file: Option<PathBuf>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

#[derive(Clone)]
pub struct JudgeProxy {
    pub provider: Provider,
    pub api_base: String,
    pub auth_base: Option<String>,
    pub auth_account: Option<String>,
    pub auth_file: PathBuf,
    pub timeout_seconds: Option<u64>,
}

fn default_plateau_threshold() -> u8 {
    DEFAULT_PLATEAU_THRESHOLD
}

fn default_min_tool_calls() -> u64 {
    DEFAULT_MIN_TOOL_CALLS
}

fn default_referee_interval_seconds() -> u64 {
    DEFAULT_REFEREE_INTERVAL_SECONDS
}

fn default_referee_reasoning_effort() -> String {
    DEFAULT_REFEREE_REASONING_EFFORT.to_owned()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRelay {
    leg_budget_dollars: f64,
    #[serde(default)]
    leg_cap_warning_percent: Option<u8>,
    #[serde(default = "default_plateau_threshold")]
    plateau_threshold: u8,
    #[serde(default = "default_min_tool_calls")]
    min_tool_calls: u64,
    #[serde(default = "default_referee_interval_seconds")]
    referee_interval_seconds: u64,
    #[serde(default = "default_referee_reasoning_effort")]
    referee_reasoning_effort: String,
    #[serde(default)]
    stretch_targets: bool,
    #[serde(default)]
    hint_first_leg: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(from = "RawRelay")]
pub struct Relay {
    pub leg_budget_dollars: f64,
    pub leg_cap_warning_percent: Option<u8>,
    pub plateau_threshold: u8,
    pub min_tool_calls: u64,
    pub referee_interval_seconds: u64,
    pub referee_reasoning_effort: String,
    pub stretch_targets: bool,
    pub hint_first_leg: bool,
}

impl Relay {
    pub fn warning_percent(&self) -> Option<u8> {
        self.leg_cap_warning_percent.filter(|&pct| pct > 0)
    }
}

impl From<RawRelay> for Relay {
    fn from(raw: RawRelay) -> Self {
        Self {
            leg_budget_dollars: raw.leg_budget_dollars,
            leg_cap_warning_percent: raw.leg_cap_warning_percent,
            plateau_threshold: raw.plateau_threshold,
            min_tool_calls: raw.min_tool_calls,
            referee_interval_seconds: raw.referee_interval_seconds,
            referee_reasoning_effort: raw.referee_reasoning_effort.trim_matches(' ').to_owned(),
            stretch_targets: raw.stretch_targets,
            hint_first_leg: raw.hint_first_leg,
        }
    }
}

#[derive(Deserialize)]
struct RawConfig {
    package: PathBuf,
    agents: u32,
    #[serde(default)]
    provider: Option<Provider>,
    model: String,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    auth_base: Option<String>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
    minutes: f64,
    budget_dollars: f64,
    #[serde(default)]
    isolated: bool,
    #[serde(default)]
    agent_program: Option<PathBuf>,
    #[serde(default)]
    agent_prompt: Option<PathBuf>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    auth_file: Option<PathBuf>,
    #[serde(default)]
    sandbox: Option<SandboxMode>,
    #[serde(default)]
    allow_host_network: Option<bool>,
    #[serde(default)]
    restarts_max: Option<u32>,
    #[serde(
        default = "default_restart_window_minutes",
        deserialize_with = "restart_window_minutes"
    )]
    restart_window_minutes: f64,
    #[serde(
        default = "default_continue_minutes_min",
        deserialize_with = "continue_minutes_min"
    )]
    continue_minutes_min: f64,
    #[serde(default = "default_continue_wait_seconds")]
    continue_wait_seconds: u64,
    #[serde(default)]
    continue_message: Option<String>,
    #[serde(default, deserialize_with = "end_warning_minutes")]
    end_warning_minutes: f64,
    #[serde(default = "default_max_pending_per_agent")]
    max_pending_per_agent: usize,
    #[serde(default)]
    judge_concurrency: Option<u32>,
    prices: Prices,
    #[serde(default)]
    operating_principle: Option<PathBuf>,
    #[serde(default)]
    roles: Option<Vec<RawRole>>,
    #[serde(default)]
    agent_memory_bytes: Option<u64>,
    #[serde(default)]
    judge_proxy: Option<BTreeMap<String, RawJudgeProxy>>,
    #[serde(default)]
    relay: Option<Relay>,
    #[serde(flatten)]
    agent: Map<String, Value>,
}

pub struct Config {
    pub package: PathBuf,
    pub agents: u32,
    pub provider: Option<Provider>,
    pub model: String,
    pub reasoning_effort: String,
    pub api_base: String,
    pub auth_base: Option<String>,
    pub max_output_tokens: Option<u64>,
    pub minutes: f64,
    pub budget_dollars: f64,
    pub isolated: bool,
    pub agent_program: Option<PathBuf>,
    pub agent_prompt: Option<PathBuf>,
    pub auth_account: Option<String>,
    pub auth_file: PathBuf,
    pub sandbox: SandboxMode,
    pub allow_host_network: Option<bool>,
    pub restarts_max: u32,
    pub restart_window_minutes: f64,
    pub continue_minutes_min: f64,
    pub continue_wait_seconds: u64,
    pub continue_message: Option<String>,
    pub end_warning_minutes: f64,
    pub max_pending_per_agent: usize,
    pub judge_concurrency: u32,
    pub prices: Prices,
    pub operating_principle: Option<PathBuf>,
    pub roles: Option<Vec<Role>>,
    pub agent_memory_bytes: Option<u64>,
    pub judge_proxy: Option<BTreeMap<String, JudgeProxy>>,
    pub relay: Option<Relay>,
    pub agent: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPreflight {
    command: String,
    time_limit_seconds: u64,
    memory_bytes: u64,
}

#[derive(Clone)]
pub struct Preflight {
    pub command: String,
    pub time_limit_seconds: u64,
    pub memory_bytes: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRecheck {
    command: String,
    time_limit_seconds: u64,
    memory_bytes: u64,
}

#[derive(Clone)]
pub struct Recheck {
    pub command: String,
    pub time_limit_seconds: u64,
    pub memory_bytes: u64,
}

fn default_judge_sandbox() -> SandboxMode {
    SandboxMode::Bwrap
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum RawObjective {
    SingleDirection {
        direction: Direction,
        #[serde(default)]
        min_delta: Option<f64>,
    },
    ParetoFrontier {
        metrics: BTreeMap<String, Direction>,
        #[serde(default)]
        epsilon: BTreeMap<String, f64>,
        #[serde(default)]
        max_entries: Option<usize>,
    },
    Catalog {},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawJudge {
    command: String,
    #[serde(default = "default_judge_sandbox")]
    sandbox: SandboxMode,
    #[serde(default)]
    mount_results: bool,
    #[serde(default)]
    preflight: Option<RawPreflight>,
    #[serde(default)]
    recheck: Option<RawRecheck>,
    objective: RawObjective,
    time_limit_seconds: u64,
    memory_bytes: u64,
}

#[derive(Clone)]
pub struct Judge {
    pub command: String,
    pub sandbox: SandboxMode,
    pub mount_results: bool,
    pub preflight: Option<Preflight>,
    pub recheck: Option<Recheck>,
    pub objective: Objective,
    pub time_limit_seconds: u64,
    pub memory_bytes: u64,
}

impl Judge {
    pub fn needs_bwrap(&self) -> bool {
        self.sandbox == SandboxMode::Bwrap
    }

    pub fn check_concurrency(&self, judge_concurrency: u32) -> Result<(), String> {
        if judge_concurrency == 0 {
            return Err("judge_concurrency is 0; give at least one".to_owned());
        }
        if self.mount_results && self.recheck.is_none() && judge_concurrency > 1 {
            return Err(format!(
                "judge_concurrency is {judge_concurrency} with mount_results: true and no recheck stage in judge.json; set judge_concurrency to 1 or configure judge.recheck in judge.json"
            ));
        }
        Ok(())
    }
}

pub struct Package {
    pub directory: PathBuf,
    pub problem: String,
    pub judge_json: Vec<u8>,
    pub judge: Judge,
    pub record: Option<Vec<String>>,
}

pub fn file_read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))
}

pub fn text_read(path: &Path) -> Result<String, String> {
    String::from_utf8(file_read(path)?).map_err(|_| format!("{} is not UTF-8 text", path.display()))
}

pub fn file_write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    std::fs::write(&temporary, bytes)
        .and_then(|()| std::fs::rename(&temporary, path))
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

pub fn directory_create(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))
}

pub fn files_regular(directory: &Path) -> Result<Vec<String>, String> {
    let unreadable = |error| format!("cannot read {}: {error}", directory.display());
    let mut names = Vec::new();
    for entry in std::fs::read_dir(directory).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let Ok(name) = entry.file_name().into_string() else {
            return Err(format!(
                "{} holds a file whose name is not UTF-8",
                directory.display()
            ));
        };
        if !entry.file_type().map_err(unreadable)?.is_file() {
            return Err(format!(
                "{name} in {} is not a regular file",
                directory.display()
            ));
        }
        names.push(name);
    }
    if names.is_empty() {
        return Err(format!("{} holds no files", directory.display()));
    }
    names.sort();
    Ok(names)
}

pub fn files_copy(from: &Path, names: &[String], to: &Path) -> Result<(), String> {
    directory_create(to)?;
    for name in names {
        std::fs::copy(from.join(name), to.join(name)).map_err(|error| {
            format!(
                "cannot copy {name} from {} to {}: {error}",
                from.display(),
                to.display()
            )
        })?;
    }
    Ok(())
}

fn absolute(path: &Path, key: &str) -> Result<(), String> {
    if path.is_absolute() {
        return Ok(());
    }
    Err(format!(
        "{key} is {}, which is not absolute; give a full path",
        path.display()
    ))
}

pub fn clean_absolute_path(
    path: &Path,
    key: &str,
    reject_trailing_slash: bool,
) -> Result<(), String> {
    absolute(path, key)?;
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!(
            "{key} is {}, which contains '..'; give a clean absolute path",
            path.display()
        ));
    }
    if !path
        .components()
        .any(|component| matches!(component, Component::Normal(_)))
    {
        return Err(format!(
            "{key} is {}, which names the root directory; give a path under /",
            path.display()
        ));
    }
    if reject_trailing_slash && path.as_os_str().as_encoded_bytes().ends_with(b"/") {
        return Err(format!(
            "{key} is {}, which ends with '/'; give a file path, not a directory",
            path.display()
        ));
    }
    Ok(())
}

fn lexically_normalize_absolute(joined: &Path) -> PathBuf {
    assert!(
        joined.is_absolute(),
        "lexical normalization requires an absolute base path"
    );
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = normalized.pop();
                if normalized.as_os_str().is_empty() {
                    normalized.push(Path::new("/"));
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(Path::new("/"));
    }
    normalized
}

pub fn resolve_cli_path(raw: &str, key: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err(format!("{key} is blank; give a path"));
    }
    let joined = if raw == "~" {
        home_dir()?
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home_dir()?.join(rest)
    } else {
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            std::env::current_dir()
                .map_err(|error| format!("cannot read working directory: {error}"))?
                .join(path)
        }
    };
    let normalized = lexically_normalize_absolute(&joined);
    clean_absolute_path(&normalized, key, false)?;
    Ok(normalized)
}

pub fn resolve_config_path(raw: &Path, run: &Path, key: &str) -> Result<PathBuf, String> {
    if raw.is_absolute() {
        return Ok(raw.to_path_buf());
    }
    if raw.as_os_str().is_empty() || raw.to_str().is_some_and(|value| value.trim().is_empty()) {
        return Err(format!("{key} is blank; give a path"));
    }
    let had_trailing_slash = raw.as_os_str().as_encoded_bytes().ends_with(b"/");
    let joined = if let Some(raw_str) = raw.to_str() {
        if raw_str == "~" {
            home_dir()?
        } else if let Some(rest) = raw_str.strip_prefix("~/") {
            home_dir()?.join(rest)
        } else {
            run.join(raw)
        }
    } else {
        run.join(raw)
    };
    let mut normalized = lexically_normalize_absolute(&joined);
    if had_trailing_slash && !normalized.as_os_str().as_encoded_bytes().ends_with(b"/") {
        let mut os: OsString = normalized.into_os_string();
        os.push("/");
        normalized = PathBuf::from(os);
    }
    Ok(normalized)
}

fn amount(value: f64, key: &str) -> Result<(), String> {
    if value.is_finite() && value > 0.0 {
        return Ok(());
    }
    Err(format!("{key} is {value}; give a number above zero"))
}

fn non_empty(value: &str, key: &str, hint: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{key} is blank; {hint}"));
    }
    Ok(())
}

pub(crate) fn duration_fits_instant(duration: Duration) -> bool {
    Instant::now()
        .checked_add(duration)
        .and_then(|deadline| deadline.checked_add(duration))
        .is_some()
}

pub fn is_valid_judge_proxy_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= JUDGE_PROXY_NAME_MAX_LEN
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_' || *byte == b'-'
        })
}

fn validate_judge_proxy_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(
            "judge_proxy has an empty endpoint name; use 1..=64 ASCII lowercase letters, digits, '_' or '-', starting with a letter or digit"
                .to_owned(),
        );
    }
    if name.len() > JUDGE_PROXY_NAME_MAX_LEN {
        return Err(format!(
            "judge_proxy endpoint name {name:?} exceeds {JUDGE_PROXY_NAME_MAX_LEN} characters; give a shorter name"
        ));
    }
    if !is_valid_judge_proxy_name(name) {
        return Err(format!(
            "judge_proxy endpoint name {name:?} is invalid; start with [a-z0-9] and use only [a-z0-9_-]"
        ));
    }
    Ok(())
}

pub fn judge_proxy_env_suffix(name: &str) -> String {
    assert!(
        is_valid_judge_proxy_name(name),
        "validated judge_proxy endpoint name: {name:?}"
    );
    name.to_ascii_uppercase().replace('-', "_")
}

pub fn judge_proxy_env_var(name: &str) -> String {
    format!("{PROXY_SOCKET_PREFIX}{}", judge_proxy_env_suffix(name))
}

pub fn scrub_proxy_env(command: &mut std::process::Command) {
    command
        .env_remove(PROXY_SOCKET_VARIABLE)
        .env_remove(PROXY_SOCKETS_VARIABLE);
    for (key, _) in std::env::vars_os() {
        if key
            .as_encoded_bytes()
            .starts_with(PROXY_SOCKET_PREFIX.as_bytes())
        {
            command.env_remove(&key);
        }
    }
}

pub fn prices_check(prices: &Prices, role: Option<&str>) -> Result<(), String> {
    for (price, field) in [
        (prices.input, "input"),
        (prices.cached_input, "cached_input"),
        (prices.output, "output"),
    ] {
        if !price.is_finite() || price < 0.0 {
            let key = match role {
                Some(name) => format!("prices.{field} of role \"{name}\""),
                None => format!("prices.{field}"),
            };
            return Err(format!(
                "{key} is {price}; give dollars per million tokens, zero or more"
            ));
        }
    }
    Ok(())
}

fn minutes_non_negative<'de, D: Deserializer<'de>>(
    deserializer: D,
    key: &str,
) -> Result<f64, D::Error> {
    let value = Value::deserialize(deserializer)?;
    value
        .as_f64()
        .filter(|minutes| {
            *minutes >= 0.0 && Duration::try_from_secs_f64(minutes * SECONDS_PER_MINUTE).is_ok()
        })
        .ok_or_else(|| {
            serde::de::Error::custom(format!("{key} is {value}; give minutes, zero or more"))
        })
}

fn default_restart_window_minutes() -> f64 {
    DEFAULT_RESTART_WINDOW_MINUTES
}

fn restart_window_minutes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    let value = Value::deserialize(deserializer)?;
    value
        .as_f64()
        .filter(|minutes| {
            *minutes > 0.0
                && Duration::try_from_secs_f64(minutes * SECONDS_PER_MINUTE)
                    .is_ok_and(|duration| !duration.is_zero())
        })
        .ok_or_else(|| {
            serde::de::Error::custom(format!(
                "restart_window_minutes is {value}; give minutes above zero"
            ))
        })
}

fn default_continue_minutes_min() -> f64 {
    DEFAULT_CONTINUE_MINUTES_MIN
}

fn continue_minutes_min<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    minutes_non_negative(deserializer, "continue_minutes_min")
}

fn default_continue_wait_seconds() -> u64 {
    DEFAULT_CONTINUE_WAIT_SECONDS
}

fn default_max_pending_per_agent() -> usize {
    DEFAULT_MAX_PENDING_PER_AGENT
}

fn end_warning_minutes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    minutes_non_negative(deserializer, "end_warning_minutes")
}

pub fn validate_role_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("a role has an empty name; give a non-empty name".to_owned());
    }
    if name == "-" {
        return Err(
            "role name \"-\" is reserved for agents without a role; give another name".to_owned(),
        );
    }
    if name
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(format!(
            "role name {name:?} contains whitespace or control characters; give a name without them"
        ));
    }
    Ok(())
}

impl Config {
    pub fn read(run: &Path) -> Result<Self, String> {
        let resolved_run = if run.is_absolute() {
            run.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|error| format!("cannot read working directory: {error}"))?
                .join(run)
        };
        let path = run.join(CONFIG_FILE_NAME);
        let raw: RawConfig = serde_json::from_slice(&file_read(&path)?).map_err(|error| {
            format!(
                "{} is not a valid run configuration: {error}",
                path.display()
            )
        })?;
        let config = Self::from_raw(raw, &resolved_run)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        config
            .check()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(config)
    }

    fn from_raw(mut raw: RawConfig, run: &Path) -> Result<Self, String> {
        for key in AGENT_KEYS_SET {
            if raw.agent.contains_key(key) {
                return Err(format!(
                    "{key} is set for each agent by the supervisor; remove it"
                ));
            }
        }
        for key in raw.agent.keys() {
            if !AGENT_PASSTHROUGH_KEYS.contains(&key.as_str()) {
                return Err(format!("unknown field `{key}`; remove it"));
            }
        }
        for (key, default_val) in DEFAULT_AGENT_PASSTHROUGH_VALUES {
            raw.agent
                .entry(key.to_owned())
                .or_insert_with(|| Value::from(default_val));
        }

        let top_provider = raw.provider.unwrap_or_default();
        let package = resolve_config_path(&raw.package, run, "package")?;
        let reasoning_effort = raw
            .reasoning_effort
            .unwrap_or_else(|| DEFAULT_REASONING_EFFORT.to_owned());
        let api_base = raw
            .api_base
            .unwrap_or_else(|| top_provider.default_api_base().to_owned());
        let max_output_tokens = match raw.max_output_tokens {
            Some(tokens) => Some(tokens),
            None if top_provider == Provider::Anthropic => {
                Some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS)
            }
            None => None,
        };
        let sandbox = raw.sandbox.unwrap_or(SandboxMode::Bwrap);
        let restarts_max = raw.restarts_max.unwrap_or(DEFAULT_RESTARTS_MAX);
        let judge_concurrency = raw.judge_concurrency.unwrap_or(DEFAULT_JUDGE_CONCURRENCY);
        let agent_program = match raw.agent_program {
            Some(path) => Some(resolve_config_path(&path, run, "agent_program")?),
            None => None,
        };
        let agent_prompt = match raw.agent_prompt {
            Some(path) => Some(resolve_config_path(&path, run, "agent_prompt")?),
            None => None,
        };
        let operating_principle = match raw.operating_principle {
            Some(path) => Some(resolve_config_path(&path, run, "operating_principle")?),
            None => None,
        };
        if raw.account.is_some() && raw.auth_file.is_some() {
            return Err("cannot set both account and auth_file; remove one".to_owned());
        }
        let (auth_file, auth_account) = match (raw.auth_file, raw.account) {
            (Some(path), None) => (resolve_config_path(&path, run, "auth_file")?, None),
            (None, Some(account)) => {
                validate_account_name(&account)?;
                let resolved = resolve_account_auth_file(&account)?;
                (resolved, Some(account))
            }
            (None, None) => {
                let account = default_account_for_provider(top_provider).to_owned();
                let resolved = resolve_account_auth_file(&account)?;
                (resolved, Some(account))
            }
            (Some(_), Some(_)) => unreachable!("checked account and auth_file conflict"),
        };

        let roles = match raw.roles {
            Some(raw_roles) => {
                let mut resolved_roles = Vec::with_capacity(raw_roles.len());
                for raw_role in raw_roles {
                    let brief = match raw_role.brief {
                        Some(path) => Some(resolve_config_path(
                            &path,
                            run,
                            &format!("the brief of role \"{}\"", raw_role.name),
                        )?),
                        None => None,
                    };
                    let role_provider = raw_role.provider.unwrap_or(top_provider);
                    let switched = role_provider != top_provider;
                    if raw_role.account.is_some() && raw_role.auth_file.is_some() {
                        return Err(format!(
                            "role \"{}\": cannot set both account and auth_file; remove one",
                            raw_role.name
                        ));
                    }
                    let (role_auth_file, role_auth_account) =
                        match (raw_role.auth_file, raw_role.account) {
                            (Some(path), None) => (
                                Some(resolve_config_path(
                                    &path,
                                    run,
                                    &format!("the auth_file of role \"{}\"", raw_role.name),
                                )?),
                                None,
                            ),
                            (None, Some(account)) => {
                                validate_account_name(&account).map_err(|error| {
                                    format!("role \"{}\": {error}", raw_role.name)
                                })?;
                                let resolved = resolve_account_auth_file(&account)?;
                                (Some(resolved), Some(account))
                            }
                            (None, None) if switched => {
                                let account =
                                    default_account_for_provider(role_provider).to_owned();
                                let resolved = resolve_account_auth_file(&account)?;
                                (Some(resolved), Some(account))
                            }
                            (None, None) => (None, None),
                            (Some(_), Some(_)) => {
                                unreachable!("checked role account and auth_file conflict")
                            }
                        };
                    let role_api_base = match raw_role.api_base {
                        Some(base) => Some(base),
                        None if switched => Some(role_provider.default_api_base().to_owned()),
                        None => None,
                    };
                    let role_max_output_tokens = match raw_role.max_output_tokens {
                        Some(tokens) => Some(tokens),
                        None if switched && role_provider == Provider::Anthropic => {
                            Some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS)
                        }
                        None => None,
                    };
                    resolved_roles.push(Role {
                        name: raw_role.name,
                        count: raw_role.count,
                        brief,
                        provider: raw_role.provider,
                        model: raw_role.model,
                        reasoning_effort: raw_role.reasoning_effort,
                        api_base: role_api_base,
                        auth_base: raw_role.auth_base,
                        auth_account: role_auth_account,
                        auth_file: role_auth_file,
                        max_output_tokens: role_max_output_tokens,
                        prices: raw_role.prices,
                        allow_host_network: raw_role.allow_host_network,
                    });
                }
                Some(resolved_roles)
            }
            None => None,
        };

        let judge_proxy = match raw.judge_proxy {
            Some(raw_endpoints) => {
                let mut endpoints = BTreeMap::new();
                for (name, raw_ep) in raw_endpoints {
                    validate_judge_proxy_name(&name)?;
                    if raw_ep.account.is_some() && raw_ep.auth_file.is_some() {
                        return Err(format!(
                            "judge_proxy.{name}: cannot set both account and auth_file; remove one"
                        ));
                    }
                    let (ep_auth_file, ep_auth_account) = match (raw_ep.auth_file, raw_ep.account) {
                        (Some(path), None) => (
                            resolve_config_path(
                                &path,
                                run,
                                &format!("judge_proxy.{name}.auth_file"),
                            )?,
                            None,
                        ),
                        (None, Some(account)) => {
                            validate_account_name(&account)
                                .map_err(|error| format!("judge_proxy.{name}: {error}"))?;
                            let resolved = resolve_account_auth_file(&account)?;
                            (resolved, Some(account))
                        }
                        (None, None) => {
                            let account = default_account_for_provider(raw_ep.provider).to_owned();
                            let resolved = resolve_account_auth_file(&account)?;
                            (resolved, Some(account))
                        }
                        (Some(_), Some(_)) => {
                            unreachable!("checked judge_proxy account and auth_file conflict")
                        }
                    };
                    let ep_api_base = raw_ep
                        .api_base
                        .unwrap_or_else(|| raw_ep.provider.default_api_base().to_owned());
                    endpoints.insert(
                        name,
                        JudgeProxy {
                            provider: raw_ep.provider,
                            api_base: ep_api_base,
                            auth_base: raw_ep.auth_base,
                            auth_account: ep_auth_account,
                            auth_file: ep_auth_file,
                            timeout_seconds: raw_ep.timeout_seconds,
                        },
                    );
                }
                Some(endpoints)
            }
            None => None,
        };

        Ok(Self {
            package,
            agents: raw.agents,
            provider: raw.provider,
            model: raw.model,
            reasoning_effort,
            api_base,
            auth_base: raw.auth_base,
            max_output_tokens,
            minutes: raw.minutes,
            budget_dollars: raw.budget_dollars,
            isolated: raw.isolated,
            agent_program,
            agent_prompt,
            auth_account,
            auth_file,
            sandbox,
            allow_host_network: raw.allow_host_network,
            restarts_max,
            restart_window_minutes: raw.restart_window_minutes,
            continue_minutes_min: raw.continue_minutes_min,
            continue_wait_seconds: raw.continue_wait_seconds,
            continue_message: raw.continue_message,
            end_warning_minutes: raw.end_warning_minutes,
            max_pending_per_agent: raw.max_pending_per_agent,
            judge_concurrency,
            prices: raw.prices,
            operating_principle,
            roles,
            agent_memory_bytes: raw.agent_memory_bytes,
            judge_proxy,
            relay: raw.relay,
            agent: raw.agent,
        })
    }

    fn check(&self) -> Result<(), String> {
        absolute(&self.package, "package")?;
        if self.agents == 0 {
            return Err("agents is 0; give at least one agent".to_owned());
        }
        if self.judge_concurrency == 0 {
            return Err("judge_concurrency is 0; give at least one".to_owned());
        }
        if self.max_pending_per_agent == 0 {
            return Err("max_pending_per_agent is 0; give an integer of at least 1".to_owned());
        }
        if self.agent_memory_bytes == Some(0) {
            return Err("agent_memory_bytes is 0; give bytes above zero".to_owned());
        }
        if self.allow_host_network == Some(true) && self.sandbox == SandboxMode::None {
            return Err(
                "allow_host_network: true requires sandbox \"bwrap\" (sandbox \"none\" already has no network isolation); set sandbox to \"bwrap\" or remove allow_host_network"
                    .to_owned(),
            );
        }
        if let Some(message) = &self.continue_message
            && message.trim().is_empty()
        {
            return Err(
                "continue_message is empty; give a non-empty message or omit it".to_owned(),
            );
        }
        if let Some(path) = &self.operating_principle {
            absolute(path, "operating_principle")?;
        }
        if let Some(judge_proxy) = &self.judge_proxy {
            if judge_proxy.is_empty() {
                return Err(
                    "judge_proxy has no endpoints; give at least one named endpoint or omit judge_proxy"
                        .to_owned(),
                );
            }
            let mut env_suffixes: BTreeMap<String, &str> = BTreeMap::new();
            for (name, endpoint) in judge_proxy {
                validate_judge_proxy_name(name)?;
                let suffix = judge_proxy_env_suffix(name);
                if let Some(previous) = env_suffixes.insert(suffix.clone(), name.as_str()) {
                    return Err(format!(
                        "judge_proxy endpoints \"{previous}\" and \"{name}\" both map to {PROXY_SOCKET_PREFIX}{suffix}; rename one so their environment variables are distinct"
                    ));
                }
                let prefix = format!("judge_proxy.{name}");
                non_empty(
                    &endpoint.api_base,
                    &format!("{prefix}.api_base"),
                    "give a non-empty API base URL",
                )?;
                crate::proxy::validate_base_url(&endpoint.api_base)
                    .map_err(|error| format!("{prefix}.api_base is not a valid URL: {error}"))?;
                if let Some(auth_base) = &endpoint.auth_base {
                    if endpoint.provider != Provider::OpenAiResponses {
                        return Err(format!(
                            "{prefix}.auth_base is only used with provider \"openai-responses\"; remove {prefix}.auth_base"
                        ));
                    }
                    non_empty(
                        auth_base,
                        &format!("{prefix}.auth_base"),
                        "give a non-empty auth base URL or omit it",
                    )?;
                    crate::proxy::validate_base_url(auth_base).map_err(|error| {
                        format!("{prefix}.auth_base is not a valid URL: {error}")
                    })?;
                }
                absolute(&endpoint.auth_file, &format!("{prefix}.auth_file"))?;
                if let Some(seconds) = endpoint.timeout_seconds {
                    if seconds == 0 {
                        return Err(format!(
                            "{prefix}.timeout_seconds is 0; give seconds above zero or omit it"
                        ));
                    }
                    if !duration_fits_instant(Duration::from_secs(seconds)) {
                        return Err(format!(
                            "{prefix}.timeout_seconds is {seconds}, which is too large to time; give fewer"
                        ));
                    }
                }
            }
        }
        if let Some(roles) = &self.roles {
            if roles.is_empty() {
                return Err("roles is empty; omit roles or give at least one role".to_owned());
            }
            let mut total: u64 = 0;
            for role in roles {
                validate_role_name(&role.name)?;
                if role.count == 0 {
                    return Err(format!(
                        "role \"{}\" has count 0; give at least one",
                        role.name
                    ));
                }
                if let Some(brief) = &role.brief {
                    absolute(brief, &format!("the brief of role \"{}\"", role.name))?;
                }
                if let Some(prices) = &role.prices {
                    prices_check(prices, Some(&role.name))?;
                }
                if role.allow_host_network == Some(true) && self.sandbox == SandboxMode::None {
                    return Err(format!(
                        "role \"{}\": allow_host_network: true requires sandbox \"bwrap\" (sandbox \"none\" already has no network isolation); set sandbox to \"bwrap\" or omit allow_host_network",
                        role.name
                    ));
                }
                total += u64::from(role.count);
            }
            if total != u64::from(self.agents) {
                return Err(format!(
                    "the total role count is {total} but agents is {}; make the role counts sum to agents",
                    self.agents
                ));
            }
        }
        if let Some(path) = &self.agent_program {
            absolute(path, "agent_program")?;
        }
        if let Some(path) = &self.agent_prompt {
            absolute(path, "agent_prompt")?;
        }
        absolute(&self.auth_file, "auth_file")?;
        non_empty(&self.model, "model", "give a non-empty model name")?;
        non_empty(
            &self.reasoning_effort,
            "reasoning_effort",
            "give a non-empty reasoning effort",
        )?;
        non_empty(&self.api_base, "api_base", "give a non-empty API base URL")?;
        crate::proxy::validate_base_url(&self.api_base)
            .map_err(|error| format!("api_base is not a valid URL: {error}"))?;
        if let Some(auth_base) = &self.auth_base {
            non_empty(
                auth_base,
                "auth_base",
                "give a non-empty auth base URL or omit it",
            )?;
            crate::proxy::validate_base_url(auth_base)
                .map_err(|error| format!("auth_base is not a valid URL: {error}"))?;
        }
        if self.max_output_tokens == Some(0) {
            return Err("max_output_tokens is 0; give tokens above zero".to_owned());
        }
        let top_provider = self.provider.unwrap_or_default();
        if top_provider != Provider::OpenAiResponses && self.auth_base.is_some() {
            return Err(
                "auth_base is only used with provider \"openai-responses\"; remove auth_base"
                    .to_owned(),
            );
        }
        if self.roles.is_none()
            && top_provider == Provider::Anthropic
            && self.max_output_tokens.is_none()
        {
            return Err(
                "max_output_tokens is required for provider \"anthropic\"; give a positive integer"
                    .to_owned(),
            );
        }
        if let Some(roles) = &self.roles {
            for role in roles {
                if let Some(role_model) = &role.model {
                    non_empty(
                        role_model,
                        &format!("the model of role \"{}\"", role.name),
                        "give a non-empty model name or omit it",
                    )?;
                }
                if let Some(effort) = &role.reasoning_effort {
                    non_empty(
                        effort,
                        &format!("the reasoning_effort of role \"{}\"", role.name),
                        "give a non-empty reasoning effort or omit it",
                    )?;
                }
                if let Some(role_api_base) = &role.api_base {
                    non_empty(
                        role_api_base,
                        &format!("the api_base of role \"{}\"", role.name),
                        "give a non-empty API base URL or omit it",
                    )?;
                    crate::proxy::validate_base_url(role_api_base).map_err(|error| {
                        format!(
                            "the api_base of role \"{}\" is not a valid URL: {error}",
                            role.name
                        )
                    })?;
                }
                if let Some(role_auth_base) = &role.auth_base {
                    non_empty(
                        role_auth_base,
                        &format!("the auth_base of role \"{}\"", role.name),
                        "give a non-empty auth base URL or omit it",
                    )?;
                    crate::proxy::validate_base_url(role_auth_base).map_err(|error| {
                        format!(
                            "the auth_base of role \"{}\" is not a valid URL: {error}",
                            role.name
                        )
                    })?;
                }
                if let Some(role_auth_file) = &role.auth_file {
                    absolute(
                        role_auth_file,
                        &format!("the auth_file of role \"{}\"", role.name),
                    )?;
                }
                if role.max_output_tokens == Some(0) {
                    return Err(format!(
                        "the max_output_tokens of role \"{}\" is 0; give tokens above zero or omit it",
                        role.name
                    ));
                }
                let role_provider = role.provider.unwrap_or(top_provider);
                if role_provider != top_provider {
                    if role.model.is_none() {
                        return Err(format!(
                            "role \"{}\" switches provider to \"{}\" without model; give model for that provider",
                            role.name,
                            role_provider.as_str()
                        ));
                    }
                    if role.api_base.is_none() {
                        return Err(format!(
                            "role \"{}\" switches provider to \"{}\" without api_base; give api_base for that provider",
                            role.name,
                            role_provider.as_str()
                        ));
                    }
                    if role.auth_file.is_none() {
                        return Err(format!(
                            "role \"{}\" switches provider to \"{}\" without auth_file; give auth_file for that provider",
                            role.name,
                            role_provider.as_str()
                        ));
                    }
                }
                let role_auth_base = if role.auth_base.is_some() {
                    role.auth_base.as_deref()
                } else if role_provider != top_provider {
                    None
                } else {
                    self.auth_base.as_deref()
                };
                if role_provider != Provider::OpenAiResponses && role_auth_base.is_some() {
                    return Err(format!(
                        "role \"{}\" uses provider \"{}\" which does not use auth_base; remove auth_base",
                        role.name,
                        role_provider.as_str()
                    ));
                }
                let role_max_output_tokens = if role.max_output_tokens.is_some() {
                    role.max_output_tokens
                } else if role_provider != top_provider {
                    None
                } else {
                    self.max_output_tokens
                };
                if role_provider == Provider::Anthropic && role_max_output_tokens.is_none() {
                    return Err(format!(
                        "role \"{}\" uses provider \"anthropic\" without max_output_tokens; give a positive integer",
                        role.name
                    ));
                }
            }
        }
        for key in AGENT_KEYS_SET {
            if self.agent.contains_key(key) {
                return Err(format!(
                    "{key} is set for each agent by the supervisor; remove it"
                ));
            }
        }
        for key in self.agent.keys() {
            if !AGENT_PASSTHROUGH_KEYS.contains(&key.as_str()) {
                return Err(format!("unknown field `{key}`; remove it"));
            }
        }
        amount(self.minutes, "minutes")?;
        if self.end_warning_minutes > 0.0 && self.end_warning_minutes >= self.minutes {
            return Err(format!(
                "end_warning_minutes is {} which is not less than minutes ({}); give a value below minutes or 0 to disable",
                self.end_warning_minutes, self.minutes
            ));
        }
        amount(self.budget_dollars, "budget_dollars")?;
        if Duration::try_from_secs_f64(self.minutes * SECONDS_PER_MINUTE)
            .ok()
            .filter(|duration| duration_fits_instant(*duration))
            .is_none()
        {
            return Err(format!(
                "minutes is {}, which is too long to time; give fewer",
                self.minutes
            ));
        }
        prices_check(&self.prices, None)?;
        if let Some(relay) = &self.relay {
            amount(relay.leg_budget_dollars, "relay.leg_budget_dollars")?;
            if let Some(percent) = relay.leg_cap_warning_percent
                && percent >= 100
            {
                return Err(format!(
                    "relay.leg_cap_warning_percent is {percent}; give an integer from 1 to 99, or 0 to disable"
                ));
            }
            if !(1..=100).contains(&relay.plateau_threshold) {
                return Err(format!(
                    "relay.plateau_threshold is {}; give an integer from 1 to 100",
                    relay.plateau_threshold
                ));
            }
            if relay.min_tool_calls == 0 {
                return Err("relay.min_tool_calls is 0; give an integer of at least 1".to_owned());
            }
            if relay.referee_interval_seconds == 0 {
                return Err(
                    "relay.referee_interval_seconds is 0; give seconds of at least 1".to_owned(),
                );
            }
            if !duration_fits_instant(Duration::from_secs(relay.referee_interval_seconds)) {
                return Err(format!(
                    "relay.referee_interval_seconds is {}, which is too large to time; give fewer",
                    relay.referee_interval_seconds
                ));
            }
            if relay.referee_reasoning_effort.is_empty() {
                return Err(
                    "relay.referee_reasoning_effort is blank; give a non-empty reasoning effort"
                        .to_owned(),
                );
            }
            if relay.referee_reasoning_effort.chars().any(char::is_control) {
                return Err(format!(
                    "relay.referee_reasoning_effort {:?} contains control characters; give a reasoning effort without them",
                    relay.referee_reasoning_effort
                ));
            }
            if relay.hint_first_leg && !relay.stretch_targets {
                return Err("relay.hint_first_leg requires relay.stretch_targets: true".to_owned());
            }
            if let Some(window) = self.agent.get("context_window_tokens")
                && window.as_u64().filter(|&tokens| tokens > 0).is_none()
            {
                return Err(format!(
                    "context_window_tokens is {window}; give an integer above zero"
                ));
            }
            if let Some(seconds) = self.agent.get("bash_timeout_seconds") {
                let Some(parsed) = seconds.as_u64().filter(|&value| value > 0) else {
                    return Err(format!(
                        "bash_timeout_seconds is {seconds}; give an integer above zero"
                    ));
                };
                if !duration_fits_instant(Duration::from_secs(parsed)) {
                    return Err(format!(
                        "bash_timeout_seconds is {parsed}, which is too large to time; give fewer"
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn context_window_tokens(&self) -> Option<u64> {
        self.agent
            .get("context_window_tokens")
            .and_then(Value::as_u64)
            .filter(|&tokens| tokens > 0)
    }

    pub fn bash_timeout_seconds(&self) -> Option<u64> {
        self.agent
            .get("bash_timeout_seconds")
            .and_then(Value::as_u64)
            .filter(|&seconds| seconds > 0)
    }

    pub fn operating_principle_read(&self) -> Result<Option<String>, String> {
        let Some(path) = &self.operating_principle else {
            return Ok(None);
        };
        let text = text_read(path)
            .map_err(|error| format!("{error}; give operating_principle a readable UTF-8 file"))?;
        if text.trim().is_empty() {
            return Err(format!(
                "{} is blank; write the operating principle in it",
                path.display()
            ));
        }
        Ok(Some(text))
    }

    pub fn role_names(&self) -> Option<Vec<String>> {
        let roles = self.roles.as_ref()?;
        let mut names = Vec::with_capacity(self.agents as usize);
        for role in roles {
            for _ in 0..role.count {
                names.push(role.name.clone());
            }
        }
        assert_eq!(names.len(), self.agents as usize);
        Some(names)
    }

    pub fn roles_read(&self) -> Result<Option<Vec<RoleSlot>>, String> {
        let Some(roles) = &self.roles else {
            return Ok(None);
        };
        let mut expanded = Vec::with_capacity(self.agents as usize);
        for role in roles {
            let brief = match &role.brief {
                Some(brief) => {
                    if let Ok(metadata) = std::fs::symlink_metadata(brief) {
                        if metadata.file_type().is_symlink() {
                            return Err(format!(
                                "{} is a symlink; give role \"{}\" a regular UTF-8 brief file",
                                brief.display(),
                                role.name
                            ));
                        }
                        if !metadata.file_type().is_file() {
                            return Err(format!(
                                "{} is not a regular file; give role \"{}\" a regular UTF-8 brief file",
                                brief.display(),
                                role.name
                            ));
                        }
                    }
                    let text = text_read(brief).map_err(|error| {
                        format!(
                            "{error}; give role \"{}\" a readable UTF-8 brief",
                            role.name
                        )
                    })?;
                    if text.trim().is_empty() {
                        return Err(format!(
                            "{} is blank; write the brief of role \"{}\" in it",
                            brief.display(),
                            role.name
                        ));
                    }
                    Some(text)
                }
                None => None,
            };
            for _ in 0..role.count {
                expanded.push(RoleSlot {
                    name: role.name.clone(),
                    brief: brief.clone(),
                });
            }
        }
        assert_eq!(expanded.len(), self.agents as usize);
        Ok(Some(expanded))
    }

    pub fn restart_window(&self) -> Duration {
        let Ok(duration) =
            Duration::try_from_secs_f64(self.restart_window_minutes * SECONDS_PER_MINUTE)
        else {
            unreachable!("validated restart_window_minutes converts to Duration");
        };
        assert!(!duration.is_zero(), "validated restart_window is non-zero");
        duration
    }

    pub fn continue_min(&self) -> Duration {
        Duration::from_secs_f64(self.continue_minutes_min * SECONDS_PER_MINUTE)
    }

    pub fn continue_message_text(&self) -> Option<String> {
        self.continue_message.as_ref().map(|message| {
            assert!(
                !message.trim().is_empty(),
                "validated continue_message is non-empty"
            );
            if message.ends_with('\n') {
                message.clone()
            } else {
                format!("{message}\n")
            }
        })
    }

    pub fn end_warning(&self) -> Duration {
        Duration::from_secs_f64(self.end_warning_minutes * SECONDS_PER_MINUTE)
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.minutes * SECONDS_PER_MINUTE)
    }

    fn role_for_agent(&self, agent: u32) -> Option<&Role> {
        assert!(
            agent >= 1 && agent <= self.agents,
            "agent {agent} is out of range 1..={}",
            self.agents
        );
        let roles = self.roles.as_ref()?;
        let mut offset: u32 = 0;
        for role in roles {
            let Some(next) = offset.checked_add(role.count) else {
                unreachable!("validated role counts sum to agents");
            };
            if agent <= next {
                return Some(role);
            }
            offset = next;
        }
        unreachable!("validated role counts sum to agents")
    }

    pub fn runner_for_agent(&self, agent: u32) -> NativeRunner<'_> {
        let role = self.role_for_agent(agent);
        let top_provider = self.provider.unwrap_or_default();
        let configured_provider = role.and_then(|role| role.provider).or(self.provider);
        let provider = configured_provider.unwrap_or_default();
        let switched_provider = role
            .and_then(|role| role.provider)
            .is_some_and(|role_provider| role_provider != top_provider);
        let model = role
            .and_then(|role| role.model.as_deref())
            .unwrap_or(&self.model);
        let reasoning_effort = role
            .and_then(|role| role.reasoning_effort.as_deref())
            .unwrap_or(&self.reasoning_effort);
        let api_base = role
            .and_then(|role| role.api_base.as_deref())
            .unwrap_or(&self.api_base);
        let auth_base = role
            .and_then(|role| role.auth_base.as_deref())
            .or(if switched_provider {
                None
            } else {
                self.auth_base.as_deref()
            });
        let auth_file = role
            .and_then(|role| role.auth_file.as_deref())
            .unwrap_or(&self.auth_file);
        let max_output_tokens =
            role.and_then(|role| role.max_output_tokens)
                .or(if switched_provider {
                    None
                } else {
                    self.max_output_tokens
                });
        let allow_host_network = role
            .and_then(|role| role.allow_host_network)
            .or(self.allow_host_network)
            .unwrap_or(false);
        NativeRunner {
            provider,
            configured_provider,
            model,
            reasoning_effort,
            api_base,
            auth_base,
            auth_file,
            max_output_tokens,
            allow_host_network,
        }
    }

    pub fn prices_for_agent(&self, agent: u32) -> &Prices {
        self.role_for_agent(agent)
            .and_then(|role| role.prices.as_ref())
            .unwrap_or(&self.prices)
    }

    pub fn model_for_agent(&self, agent: u32) -> &str {
        self.runner_for_agent(agent).model
    }

    pub fn role_name_for_agent(&self, agent: u32) -> Option<&str> {
        self.role_for_agent(agent).map(|role| role.name.as_str())
    }

    pub fn agent_config(&self, native: &NativeRunner<'_>) -> Value {
        let mut config = self.agent.clone();
        if let Some(provider) = native.configured_provider {
            config.insert("provider".to_owned(), Value::from(provider.as_str()));
        }
        config.insert("model".to_owned(), Value::from(native.model.to_owned()));
        config.insert(
            "reasoning_effort".to_owned(),
            Value::from(native.reasoning_effort.to_owned()),
        );
        config.insert(
            "api_base".to_owned(),
            Value::from(native.api_base.to_owned()),
        );
        if let Some(max_output_tokens) = native.max_output_tokens {
            config.insert(
                "max_output_tokens".to_owned(),
                Value::from(max_output_tokens),
            );
        }
        config.insert(
            "workdir".to_owned(),
            Value::from(crate::supervise::WORK_DIRECTORY_NAME),
        );
        if self.sandbox == SandboxMode::Bwrap {
            config.insert(
                "proxy_socket".to_owned(),
                Value::from(crate::proxy::PROXY_SOCKET_INSIDE),
            );
        } else {
            if let Some(auth_base) = native.auth_base {
                config.insert("auth_base".to_owned(), Value::from(auth_base.to_owned()));
            }
            config.insert(
                "auth_file".to_owned(),
                Value::from(native.auth_file.display().to_string()),
            );
        }
        Value::Object(config)
    }
}

impl RawJudge {
    fn into_judge(self) -> Result<Judge, String> {
        let objective = match self.objective {
            RawObjective::SingleDirection {
                direction,
                min_delta,
            } => {
                if let Some(delta) = min_delta
                    && (!delta.is_finite() || delta < 0.0)
                {
                    return Err(format!(
                        "objective.min_delta is {delta}; give a finite number zero or more"
                    ));
                }
                Objective::SingleDirection {
                    direction,
                    min_delta,
                }
            }
            RawObjective::ParetoFrontier {
                metrics,
                epsilon,
                max_entries,
            } => {
                if metrics.is_empty() {
                    return Err("objective.metrics is empty; give at least one metric".to_owned());
                }
                for name in metrics.keys() {
                    if name.is_empty() {
                        return Err("a metric has an empty name; give a non-empty name".to_owned());
                    }
                    if name == "-" {
                        return Err("metric name \"-\" is reserved; give another name".to_owned());
                    }
                    if name.chars().any(|character| {
                        character.is_whitespace()
                            || character.is_control()
                            || character == '='
                            || character == ','
                    }) {
                        return Err(format!(
                            "metric name {:?} contains whitespace, control characters, '=' or ','; give a name without them",
                            name
                        ));
                    }
                }
                for (name, &value) in &epsilon {
                    if !metrics.contains_key(name) {
                        return Err(format!(
                            "objective.epsilon names unknown metric {name:?}; every epsilon key must appear in objective.metrics"
                        ));
                    }
                    if !value.is_finite() || value < 0.0 {
                        return Err(format!(
                            "objective.epsilon.{name} is {value}; give a finite number zero or more"
                        ));
                    }
                }
                if max_entries == Some(0) {
                    return Err(
                        "objective.max_entries is 0; give an integer of at least 1 or omit max_entries"
                            .to_owned(),
                    );
                }
                Objective::ParetoFrontier {
                    metrics,
                    epsilon,
                    max_entries,
                }
            }
            RawObjective::Catalog {} => Objective::Catalog,
        };
        let preflight = match self.preflight {
            Some(raw) => {
                if raw.command.trim().is_empty() {
                    return Err(
                        "preflight.command is empty; give the shell command that preflights a submission"
                            .to_owned(),
                    );
                }
                if raw.time_limit_seconds == 0 || raw.memory_bytes == 0 {
                    return Err(
                        "preflight has a zero time_limit_seconds or memory_bytes; give both above zero"
                            .to_owned(),
                    );
                }
                if !duration_fits_instant(Duration::from_secs(raw.time_limit_seconds)) {
                    return Err(format!(
                        "preflight.time_limit_seconds is {}, which is too large to time; give fewer",
                        raw.time_limit_seconds
                    ));
                }
                Some(Preflight {
                    command: raw.command,
                    time_limit_seconds: raw.time_limit_seconds,
                    memory_bytes: raw.memory_bytes,
                })
            }
            None => None,
        };
        let recheck = match self.recheck {
            Some(raw) => {
                if raw.command.trim().is_empty() {
                    return Err(
                        "recheck.command is empty; give the shell command that rechecks a submission before commit"
                            .to_owned(),
                    );
                }
                if raw.time_limit_seconds == 0 || raw.memory_bytes == 0 {
                    return Err(
                        "recheck has a zero time_limit_seconds or memory_bytes; give both above zero"
                            .to_owned(),
                    );
                }
                if !duration_fits_instant(Duration::from_secs(raw.time_limit_seconds)) {
                    return Err(format!(
                        "recheck.time_limit_seconds is {}, which is too large to time; give fewer",
                        raw.time_limit_seconds
                    ));
                }
                Some(Recheck {
                    command: raw.command,
                    time_limit_seconds: raw.time_limit_seconds,
                    memory_bytes: raw.memory_bytes,
                })
            }
            None => None,
        };
        if self.mount_results && self.sandbox != SandboxMode::Bwrap {
            return Err(
                "mount_results: true requires judge sandbox \"bwrap\"; set sandbox to \"bwrap\" or omit mount_results"
                    .to_owned(),
            );
        }
        Ok(Judge {
            command: self.command,
            sandbox: self.sandbox,
            mount_results: self.mount_results,
            preflight,
            recheck,
            objective,
            time_limit_seconds: self.time_limit_seconds,
            memory_bytes: self.memory_bytes,
        })
    }
}

impl Package {
    pub fn read(directory: &Path) -> Result<Self, String> {
        let directory = directory
            .canonicalize()
            .map_err(|error| format!("cannot use the package {}: {error}", directory.display()))?;
        let problem = text_read(&directory.join(PROBLEM_FILE_NAME))?;
        let judge_path = directory.join(JUDGE_FILE_NAME);
        let judge_json = file_read(&judge_path)?;
        let raw_judge: RawJudge = serde_json::from_slice(&judge_json).map_err(|error| {
            format!(
                "{} is not a judge description with command, objective, time_limit_seconds and memory_bytes: {error}",
                judge_path.display()
            )
        })?;
        let judge = raw_judge
            .into_judge()
            .map_err(|error| format!("{}: {error}", judge_path.display()))?;
        if judge.command.trim().is_empty() {
            return Err(format!(
                "{} has an empty command; give the shell command that judges a submission",
                judge_path.display()
            ));
        }
        if judge.time_limit_seconds == 0 || judge.memory_bytes == 0 {
            return Err(format!(
                "{} has a zero time_limit_seconds or memory_bytes; give both above zero",
                judge_path.display()
            ));
        }
        if !duration_fits_instant(Duration::from_secs(judge.time_limit_seconds)) {
            return Err(format!(
                "{}: time_limit_seconds is {}, which is too large to time; give fewer",
                judge_path.display(),
                judge.time_limit_seconds
            ));
        }
        let record_directory = directory.join(RECORD_DIRECTORY_NAME);
        let record = if record_directory.exists() {
            Some(files_regular(&record_directory)?)
        } else {
            None
        };
        if matches!(judge.objective, Objective::SingleDirection { .. })
            && let Some(files) = &record
            && files.iter().any(|name| name == RECORD_FILE_NAME)
        {
            return Err(format!(
                "{} cannot contain {RECORD_FILE_NAME} on a single-direction package because {RECORD_FILE_NAME} is reserved for record metadata; rename that file",
                record_directory.display()
            ));
        }
        Ok(Self {
            directory,
            problem,
            judge_json,
            judge,
            record,
        })
    }

    pub fn record_directory(&self) -> PathBuf {
        self.directory.join(RECORD_DIRECTORY_NAME)
    }
}
