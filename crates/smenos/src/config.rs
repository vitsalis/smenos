use crate::auth::{
    default_account_for_provider, home_dir, resolve_account_auth_file, validate_account_name,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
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
pub const SUBMIT_COMMAND: &str = "submit";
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
pub const TEST_AGENT_PROGRAM_VARIABLE: &str = "SMENOS_TEST_AGENT_PROGRAM";
pub const TEST_CONTINUE_WAIT_SECONDS_VARIABLE: &str = "SMENOS_TEST_CONTINUE_WAIT_SECONDS";
const JUDGE_PROXY_NAME_MAX_LEN: usize = 64;
pub const PROBLEM_FILE_NAME: &str = "problem.md";
pub const JUDGE_FILE_NAME: &str = "judge.json";
const SECONDS_PER_MINUTE: f64 = 60.0;
pub const DEFAULT_REASONING_EFFORT: &str = "high";
pub const DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS: u64 = 32_768;
pub const DEFAULT_RESTARTS_MAX: u32 = 3;
pub const DEFAULT_RESTART_WINDOW_MINUTES: f64 = 60.0;
pub const DEFAULT_CONTINUE_MINUTES_MIN: f64 = 2.0;
pub const DEFAULT_CONTINUE_WAIT_SECONDS: u64 = 10;
pub const DEFAULT_JUDGE_CONCURRENCY: u32 = 1;
pub const RELAY_PLATEAU_THRESHOLD: u8 = 80;
pub const RELAY_MIN_TOOL_CALLS: u64 = 8;
pub const DEFAULT_REFEREE_INTERVAL_SECONDS: u64 = 720;
pub const RELAY_REFEREE_REASONING_EFFORT: &str = "medium";
pub const DEFAULT_BASH_TIMEOUT_SECONDS: u64 = 120;
pub const MIN_BASH_TIMEOUT_SECONDS_MAX: u64 = 300;
pub const DEFAULT_BASH_OUTPUT_BYTES_MAX: u64 = 40_000;
pub const DEFAULT_MODEL_CALL_SECONDS_MAX: u64 = 900;
pub const DEFAULT_RETRIES: u64 = 3;
pub const DEFAULT_RETRY_WAIT_SECONDS: u64 = 10;
pub const DEFAULT_REFUSALS_MAX: u64 = 3;
const DEFAULT_CONTEXT_WINDOW_ANTHROPIC: u64 = 200_000;
const DEFAULT_CONTEXT_WINDOW_OPENAI: u64 = 272_000;
const DEFAULT_CONTEXT_WINDOW_OPENROUTER: u64 = 128_000;

pub use agent::Provider;

pub fn default_context_window_tokens(provider: Provider) -> u64 {
    match provider {
        Provider::Anthropic => DEFAULT_CONTEXT_WINDOW_ANTHROPIC,
        Provider::OpenAiResponses => DEFAULT_CONTEXT_WINDOW_OPENAI,
        Provider::OpenRouter => DEFAULT_CONTEXT_WINDOW_OPENROUTER,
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
    pub account: &'a str,
    pub auth_file: &'a Path,
    pub max_output_tokens: Option<u64>,
    pub context_window_tokens: u64,
    pub allow_host_network: bool,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAgentSpec {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    count: Option<u32>,
    #[serde(default)]
    provider: Option<Provider>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    prices: Option<Prices>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
    #[serde(default)]
    allow_host_network: Option<bool>,
    #[serde(default)]
    brief: Option<PathBuf>,
}

enum RawAgents {
    Count(u32),
    Specs(Vec<RawAgentSpec>),
}

impl<'de> Deserialize<'de> for RawAgents {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        match value {
            Value::Number(_) => {
                let count = u32::deserialize(value).map_err(|_| {
                    serde::de::Error::custom(
                        "agents must be a positive integer or a non-empty array of agent specs",
                    )
                })?;
                Ok(RawAgents::Count(count))
            }
            Value::Array(_) => {
                let specs =
                    Vec::<RawAgentSpec>::deserialize(value).map_err(serde::de::Error::custom)?;
                Ok(RawAgents::Specs(specs))
            }
            _ => Err(serde::de::Error::custom(
                "agents must be a positive integer or a non-empty array of agent specs",
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentSlot {
    pub name: Option<String>,
    pub brief: Option<PathBuf>,
    pub brief_raw: Option<PathBuf>,
    pub provider: Provider,
    pub configured_provider: Option<Provider>,
    pub model: String,
    pub reasoning_effort: String,
    pub api_base: String,
    pub account: String,
    pub auth_file: PathBuf,
    pub max_output_tokens: Option<u64>,
    pub context_window_tokens: u64,
    pub prices: Prices,
    pub allow_host_network: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentGroup {
    pub slot: AgentSlot,
    pub count: u32,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawJudgeProxy {
    #[serde(default)]
    provider: Provider,
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

#[derive(Clone)]
pub struct JudgeProxy {
    pub provider: Provider,
    pub api_base: String,
    pub api_base_configured: bool,
    pub auth_account: String,
    pub account_configured: bool,
    pub auth_file: PathBuf,
    pub timeout_seconds: Option<u64>,
}

fn default_referee_interval_seconds() -> u64 {
    DEFAULT_REFEREE_INTERVAL_SECONDS
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Relay {
    pub leg_budget_dollars: f64,
    #[serde(default = "default_referee_interval_seconds")]
    pub referee_interval_seconds: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    package: PathBuf,
    agents: RawAgents,
    #[serde(default)]
    provider: Option<Provider>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
    minutes: f64,
    budget_dollars: f64,
    #[serde(default)]
    isolated: bool,
    #[serde(default)]
    sandbox: Option<SandboxMode>,
    #[serde(default)]
    allow_host_network: Option<bool>,
    #[serde(default)]
    judge_concurrency: Option<u32>,
    #[serde(default)]
    prices: Option<Prices>,
    #[serde(default)]
    agent_memory_bytes: Option<u64>,
    #[serde(default)]
    judge_proxy: Option<BTreeMap<String, RawJudgeProxy>>,
    #[serde(default)]
    relay: Option<Relay>,
    #[serde(default)]
    bash_timeout_seconds: Option<u64>,
    #[serde(default)]
    context_window_tokens: Option<u64>,
}

pub struct Config {
    pub package: PathBuf,
    pub package_raw: PathBuf,
    pub agents: u32,
    pub agents_is_list: bool,
    pub groups: Vec<AgentGroup>,
    pub provider: Option<Provider>,
    pub model: Option<String>,
    pub reasoning_effort: String,
    pub reasoning_effort_configured: bool,
    pub api_base: String,
    pub api_base_configured: bool,
    pub account: Option<String>,
    pub max_output_tokens: Option<u64>,
    pub max_output_tokens_configured: bool,
    pub minutes: f64,
    pub budget_dollars: f64,
    pub isolated: bool,
    pub sandbox: SandboxMode,
    pub allow_host_network: Option<bool>,
    pub restarts_max: u32,
    pub judge_concurrency: u32,
    pub prices: Option<Prices>,
    pub agent_memory_bytes: Option<u64>,
    pub judge_proxy: Option<BTreeMap<String, JudgeProxy>>,
    pub relay: Option<Relay>,
    pub bash_timeout_seconds: u64,
    pub bash_timeout_seconds_configured: bool,
    pub context_window_tokens_override: Option<u64>,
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

pub fn relative_path_between(from_dir: &Path, to_path: &Path) -> Option<PathBuf> {
    let from_parts: Vec<_> = from_dir
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    let to_parts: Vec<_> = to_path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    let common = from_parts
        .iter()
        .zip(&to_parts)
        .take_while(|(left, right)| left == right)
        .count();
    if common == 0 {
        return None;
    }
    let mut relative = PathBuf::new();
    for _ in common..from_parts.len() {
        relative.push("..");
    }
    for part in &to_parts[common..] {
        relative.push(part);
    }
    if relative.as_os_str().is_empty() {
        return None;
    }
    Some(relative)
}

pub fn relative_package_hint(raw: &Path, run: &Path) -> String {
    if raw.is_absolute()
        || raw
            .to_str()
            .is_some_and(|value| value == "~" || value.starts_with("~/"))
    {
        return String::new();
    }
    format!(
        "; relative paths in {CONFIG_FILE_NAME} resolve relative to the run directory {} (for example, \"../../my-problem\")",
        run.display()
    )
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

fn format_config_path(resolved: &Path, raw_hint: Option<&Path>, run: &Path) -> String {
    if let Some(raw) = raw_hint
        && resolve_config_path(raw, run, "path").is_ok_and(|path| path == resolved)
    {
        return raw.display().to_string();
    }
    if let Some(relative) = relative_path_between(run, resolved)
        && resolve_config_path(&relative, run, "path").is_ok_and(|path| path == resolved)
    {
        return relative.display().to_string();
    }
    resolved.display().to_string()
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
        .env_remove(PROXY_SOCKETS_VARIABLE)
        .env_remove(TEST_AGENT_PROGRAM_VARIABLE)
        .env_remove(TEST_CONTINUE_WAIT_SECONDS_VARIABLE);
    for (key, _) in std::env::vars_os() {
        if key
            .as_encoded_bytes()
            .starts_with(PROXY_SOCKET_PREFIX.as_bytes())
        {
            command.env_remove(&key);
        }
    }
}

pub fn prices_check(prices: &Prices, label: Option<&str>) -> Result<(), String> {
    for (price, field) in [
        (prices.input, "input"),
        (prices.cached_input, "cached_input"),
        (prices.output, "output"),
    ] {
        if !price.is_finite() || price < 0.0 {
            let key = match label {
                Some(name) => format!("prices.{field} of {name}"),
                None => format!("prices.{field}"),
            };
            return Err(format!(
                "{key} is {price}; give dollars per million tokens, zero or more"
            ));
        }
    }
    Ok(())
}

pub fn validate_agent_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("an agent has an empty name; give a non-empty name".to_owned());
    }
    if name == "-" {
        return Err(
            "agent name \"-\" is reserved for unnamed agents; give another name".to_owned(),
        );
    }
    if name
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(format!(
            "agent name {name:?} contains whitespace or control characters; give a name without them"
        ));
    }
    Ok(())
}

fn build_agent_passthrough_map(bash_timeout_seconds: u64) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(
        "bash_timeout_seconds".to_owned(),
        Value::from(bash_timeout_seconds),
    );
    map.insert(
        "bash_timeout_seconds_max".to_owned(),
        Value::from(bash_timeout_seconds.max(MIN_BASH_TIMEOUT_SECONDS_MAX)),
    );
    map.insert(
        "bash_output_bytes_max".to_owned(),
        Value::from(DEFAULT_BASH_OUTPUT_BYTES_MAX),
    );
    map.insert(
        "model_call_seconds_max".to_owned(),
        Value::from(DEFAULT_MODEL_CALL_SECONDS_MAX),
    );
    map.insert("retries".to_owned(), Value::from(DEFAULT_RETRIES));
    map.insert(
        "retry_wait_seconds".to_owned(),
        Value::from(DEFAULT_RETRY_WAIT_SECONDS),
    );
    map.insert("refusals_max".to_owned(), Value::from(DEFAULT_REFUSALS_MAX));
    map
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

    fn from_raw(raw: RawConfig, run: &Path) -> Result<Self, String> {
        let top_provider = raw.provider.unwrap_or_default();
        let package_raw = raw.package.clone();
        let package = resolve_config_path(&raw.package, run, "package")?;
        let reasoning_effort_configured = raw.reasoning_effort.is_some();
        let reasoning_effort = raw
            .reasoning_effort
            .unwrap_or_else(|| DEFAULT_REASONING_EFFORT.to_owned());
        let api_base_configured = raw.api_base.is_some();
        let api_base = raw
            .api_base
            .unwrap_or_else(|| top_provider.default_api_base().to_owned());
        let max_output_tokens_configured = raw.max_output_tokens.is_some();
        let max_output_tokens = match raw.max_output_tokens {
            Some(tokens) => Some(tokens),
            None if top_provider == Provider::Anthropic => {
                Some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS)
            }
            None => None,
        };
        let sandbox = raw.sandbox.unwrap_or(SandboxMode::Bwrap);
        let judge_concurrency = raw.judge_concurrency.unwrap_or(DEFAULT_JUDGE_CONCURRENCY);
        let bash_timeout_seconds_configured = raw.bash_timeout_seconds.is_some();
        let bash_timeout_seconds = raw
            .bash_timeout_seconds
            .unwrap_or(DEFAULT_BASH_TIMEOUT_SECONDS);
        let context_window_tokens_override = raw.context_window_tokens;
        if let Some(account) = &raw.account {
            validate_account_name(account)?;
        }
        let top_account = raw
            .account
            .clone()
            .unwrap_or_else(|| default_account_for_provider(top_provider).to_owned());
        let top_auth_file = resolve_account_auth_file(&top_account)?;

        let (agents_is_list, agents, groups) = match raw.agents {
            RawAgents::Count(count) => {
                if count == 0 {
                    return Err("agents is 0; give at least one agent".to_owned());
                }
                let Some(model) = raw.model.as_ref() else {
                    return Err(
                        "model is required when agents is a number; give model or use an agents array"
                            .to_owned(),
                    );
                };
                let Some(prices) = raw.prices.as_ref() else {
                    return Err(
                        "prices is required when agents is a number; give prices or use an agents array"
                            .to_owned(),
                    );
                };
                let context_window_tokens = context_window_tokens_override
                    .unwrap_or_else(|| default_context_window_tokens(top_provider));
                let slot = AgentSlot {
                    name: None,
                    brief: None,
                    brief_raw: None,
                    provider: top_provider,
                    configured_provider: raw.provider,
                    model: model.clone(),
                    reasoning_effort: reasoning_effort.clone(),
                    api_base: api_base.clone(),
                    account: top_account.clone(),
                    auth_file: top_auth_file.clone(),
                    max_output_tokens,
                    context_window_tokens,
                    prices: prices.clone(),
                    allow_host_network: raw.allow_host_network.unwrap_or(false),
                };
                (false, count, vec![AgentGroup { slot, count }])
            }
            RawAgents::Specs(specs) => {
                if specs.is_empty() {
                    return Err("agents is empty; give at least one agent".to_owned());
                }
                let mut groups: Vec<AgentGroup> = Vec::with_capacity(specs.len());
                let mut total: u32 = 0;
                for (index, spec) in specs.into_iter().enumerate() {
                    if let Some(name) = &spec.name {
                        validate_agent_name(name)?;
                    }
                    let label = match &spec.name {
                        Some(name) => format!("agent \"{name}\""),
                        None => format!("agents[{index}]"),
                    };
                    let count = spec.count.unwrap_or(1);
                    if count == 0 {
                        return Err(format!("{label} has count 0; give at least one"));
                    }
                    let Some(next_total) = total.checked_add(count) else {
                        return Err("total agent count exceeds maximum supported count".to_owned());
                    };
                    total = next_total;
                    let spec_provider = spec.provider.unwrap_or(top_provider);
                    let switched = spec_provider != top_provider;
                    let configured_provider = spec.provider.or(raw.provider);
                    let model = if switched {
                        match spec.model {
                            Some(model) => model,
                            None => {
                                return Err(format!(
                                    "{label} switches provider to \"{}\" without model; give model for that provider",
                                    spec_provider.as_str()
                                ));
                            }
                        }
                    } else {
                        match spec.model.or_else(|| raw.model.clone()) {
                            Some(model) => model,
                            None => {
                                return Err(format!(
                                    "{label} has no model and top-level model is omitted; give model on the agent entry or at top level"
                                ));
                            }
                        }
                    };
                    let prices = match spec.prices.or_else(|| raw.prices.clone()) {
                        Some(prices) => prices,
                        None => {
                            return Err(format!(
                                "{label} has no prices and top-level prices is omitted; give prices on the agent entry or at top level"
                            ));
                        }
                    };
                    let account = match spec.account {
                        Some(account) => {
                            validate_account_name(&account)
                                .map_err(|error| format!("{label}: {error}"))?;
                            account
                        }
                        None if switched => default_account_for_provider(spec_provider).to_owned(),
                        None => top_account.clone(),
                    };
                    let auth_file = resolve_account_auth_file(&account)?;
                    let spec_api_base = match spec.api_base {
                        Some(base) => base,
                        None if switched => spec_provider.default_api_base().to_owned(),
                        None => api_base.clone(),
                    };
                    let spec_max_output_tokens = match spec.max_output_tokens {
                        Some(tokens) => Some(tokens),
                        None if switched && spec_provider == Provider::Anthropic => {
                            Some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS)
                        }
                        None if switched => None,
                        None => max_output_tokens,
                    };
                    let spec_context_window_tokens = context_window_tokens_override
                        .unwrap_or_else(|| default_context_window_tokens(spec_provider));
                    let spec_reasoning_effort = spec
                        .reasoning_effort
                        .unwrap_or_else(|| reasoning_effort.clone());
                    let spec_allow_host_network = spec
                        .allow_host_network
                        .or(raw.allow_host_network)
                        .unwrap_or(false);
                    let (brief, brief_raw) = match spec.brief {
                        Some(raw_path) => {
                            let resolved = resolve_config_path(
                                &raw_path,
                                run,
                                &format!("the brief of {label}"),
                            )?;
                            (Some(resolved), Some(raw_path))
                        }
                        None => (None, None),
                    };
                    let slot = AgentSlot {
                        name: spec.name,
                        brief,
                        brief_raw,
                        provider: spec_provider,
                        configured_provider,
                        model,
                        reasoning_effort: spec_reasoning_effort,
                        api_base: spec_api_base,
                        account,
                        auth_file,
                        max_output_tokens: spec_max_output_tokens,
                        context_window_tokens: spec_context_window_tokens,
                        prices,
                        allow_host_network: spec_allow_host_network,
                    };
                    groups.push(AgentGroup { slot, count });
                }
                (true, total, groups)
            }
        };

        let judge_proxy = match raw.judge_proxy {
            Some(raw_endpoints) => {
                let mut endpoints = BTreeMap::new();
                for (name, raw_ep) in raw_endpoints {
                    validate_judge_proxy_name(&name)?;
                    let account_configured = raw_ep.account.is_some();
                    let ep_account = match raw_ep.account {
                        Some(account) => {
                            validate_account_name(&account)
                                .map_err(|error| format!("judge_proxy.{name}: {error}"))?;
                            account
                        }
                        None => default_account_for_provider(raw_ep.provider).to_owned(),
                    };
                    let ep_auth_file = resolve_account_auth_file(&ep_account)?;
                    let api_base_configured = raw_ep.api_base.is_some();
                    let ep_api_base = raw_ep
                        .api_base
                        .unwrap_or_else(|| raw_ep.provider.default_api_base().to_owned());
                    endpoints.insert(
                        name,
                        JudgeProxy {
                            provider: raw_ep.provider,
                            api_base: ep_api_base,
                            api_base_configured,
                            auth_account: ep_account,
                            account_configured,
                            auth_file: ep_auth_file,
                            timeout_seconds: raw_ep.timeout_seconds,
                        },
                    );
                }
                Some(endpoints)
            }
            None => None,
        };

        let agent = build_agent_passthrough_map(bash_timeout_seconds);

        Ok(Self {
            package,
            package_raw,
            agents,
            agents_is_list,
            groups,
            provider: raw.provider,
            model: raw.model,
            reasoning_effort,
            reasoning_effort_configured,
            api_base,
            api_base_configured,
            account: raw.account,
            max_output_tokens,
            max_output_tokens_configured,
            minutes: raw.minutes,
            budget_dollars: raw.budget_dollars,
            isolated: raw.isolated,
            sandbox,
            allow_host_network: raw.allow_host_network,
            restarts_max: DEFAULT_RESTARTS_MAX,
            judge_concurrency,
            prices: raw.prices,
            agent_memory_bytes: raw.agent_memory_bytes,
            judge_proxy,
            relay: raw.relay,
            bash_timeout_seconds,
            bash_timeout_seconds_configured,
            context_window_tokens_override,
            agent,
        })
    }

    fn check(&self) -> Result<(), String> {
        absolute(&self.package, "package")?;
        if self.agents == 0 || self.groups.is_empty() {
            return Err("agents is 0; give at least one agent".to_owned());
        }
        let mut counted: u32 = 0;
        for group in &self.groups {
            assert!(group.count >= 1, "agent group count must be at least 1");
            let Some(next) = counted.checked_add(group.count) else {
                unreachable!("agent group counts must not overflow");
            };
            counted = next;
        }
        assert_eq!(
            counted, self.agents,
            "agent group counts match agents count"
        );
        if self.judge_concurrency == 0 {
            return Err("judge_concurrency is 0; give at least one".to_owned());
        }
        if self.agent_memory_bytes == Some(0) {
            return Err("agent_memory_bytes is 0; give bytes above zero".to_owned());
        }
        if self.bash_timeout_seconds == 0 {
            return Err("bash_timeout_seconds is 0; give seconds above zero".to_owned());
        }
        if self.context_window_tokens_override == Some(0) {
            return Err("context_window_tokens is 0; give tokens above zero".to_owned());
        }
        if self.allow_host_network == Some(true) && self.sandbox == SandboxMode::None {
            return Err(
                "allow_host_network: true requires sandbox \"bwrap\" (sandbox \"none\" already has no network isolation); set sandbox to \"bwrap\" or remove allow_host_network"
                    .to_owned(),
            );
        }
        if let Some(model) = &self.model {
            non_empty(model, "model", "give a non-empty model name")?;
        }
        non_empty(
            &self.reasoning_effort,
            "reasoning_effort",
            "give a non-empty reasoning effort",
        )?;
        non_empty(&self.api_base, "api_base", "give a non-empty API base URL")?;
        crate::proxy::validate_base_url(&self.api_base)
            .map_err(|error| format!("api_base is not a valid URL: {error}"))?;
        if self.max_output_tokens == Some(0) {
            return Err("max_output_tokens is 0; give tokens above zero".to_owned());
        }
        if let Some(prices) = &self.prices {
            prices_check(prices, None)?;
        }
        let mut first_agent: u32 = 1;
        for group in &self.groups {
            let slot = &group.slot;
            let label = match &slot.name {
                Some(name) => format!("agent \"{name}\""),
                None => format!("agent {first_agent}"),
            };
            if let Some(name) = &slot.name {
                validate_agent_name(name)?;
            }
            if let Some(brief) = &slot.brief {
                absolute(brief, &format!("the brief of {label}"))?;
            }
            non_empty(
                &slot.model,
                &format!("the model of {label}"),
                "give a non-empty model name",
            )?;
            non_empty(
                &slot.reasoning_effort,
                &format!("the reasoning_effort of {label}"),
                "give a non-empty reasoning effort",
            )?;
            non_empty(
                &slot.api_base,
                &format!("the api_base of {label}"),
                "give a non-empty API base URL",
            )?;
            crate::proxy::validate_base_url(&slot.api_base)
                .map_err(|error| format!("the api_base of {label} is not a valid URL: {error}"))?;
            validate_account_name(&slot.account).map_err(|error| format!("{label}: {error}"))?;
            if slot.max_output_tokens == Some(0) {
                return Err(format!(
                    "the max_output_tokens of {label} is 0; give tokens above zero or omit it"
                ));
            }
            if slot.provider == Provider::Anthropic && slot.max_output_tokens.is_none() {
                return Err(format!(
                    "{label} uses provider \"anthropic\" without max_output_tokens; give a positive integer"
                ));
            }
            if slot.allow_host_network && self.sandbox == SandboxMode::None {
                return Err(format!(
                    "{label}: allow_host_network: true requires sandbox \"bwrap\" (sandbox \"none\" already has no network isolation); set sandbox to \"bwrap\" or omit allow_host_network"
                ));
            }
            prices_check(&slot.prices, Some(&label))?;
            first_agent = first_agent.saturating_add(group.count);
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
                validate_account_name(&endpoint.auth_account)
                    .map_err(|error| format!("{prefix}: {error}"))?;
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
        amount(self.minutes, "minutes")?;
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
        if let Some(relay) = &self.relay {
            amount(relay.leg_budget_dollars, "relay.leg_budget_dollars")?;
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
        }
        Ok(())
    }

    pub fn agent_count(&self) -> u32 {
        self.agents
    }

    pub fn slot(&self, agent: u32) -> &AgentSlot {
        let count = self.agent_count();
        assert!(
            agent >= 1 && agent <= count,
            "agent {agent} is out of range 1..={count}"
        );
        let mut remaining = agent - 1;
        for group in &self.groups {
            assert!(group.count >= 1, "agent group count must be at least 1");
            if remaining < group.count {
                return &group.slot;
            }
            remaining -= group.count;
        }
        unreachable!("agent {agent} must fall within validated groups");
    }

    pub fn slot_mut(&mut self, agent: u32) -> &mut AgentSlot {
        assert!(
            agent >= 1 && agent <= self.agents,
            "agent {agent} is out of range 1..={}",
            self.agents
        );
        let mut remaining = agent - 1;
        let mut found = None;
        for (index, group) in self.groups.iter().enumerate() {
            assert!(group.count >= 1, "agent group count must be at least 1");
            if remaining < group.count {
                found = Some((index, remaining));
                break;
            }
            remaining -= group.count;
        }
        let Some((index, offset)) = found else {
            unreachable!("agent {agent} must fall within validated groups");
        };
        if self.groups[index].count == 1 {
            return &mut self.groups[index].slot;
        }
        let total = self.groups[index].count;
        let before = offset;
        let after = total - offset - 1;
        let slot = self.groups[index].slot.clone();
        let mut replacement = Vec::with_capacity(3);
        if before > 0 {
            replacement.push(AgentGroup {
                slot: slot.clone(),
                count: before,
            });
        }
        let target_offset = replacement.len();
        replacement.push(AgentGroup {
            slot: slot.clone(),
            count: 1,
        });
        if after > 0 {
            replacement.push(AgentGroup { slot, count: after });
        }
        self.groups.splice(index..=index, replacement);
        &mut self.groups[index + target_offset].slot
    }

    pub fn slot_name(&self, agent: u32) -> Option<&str> {
        self.slot(agent).name.as_deref()
    }

    pub fn role_names(&self) -> Option<Vec<String>> {
        if self.groups.iter().all(|group| group.slot.name.is_none()) {
            return None;
        }
        let mut names = Vec::with_capacity(self.agents as usize);
        for group in &self.groups {
            let name = group.slot.name.as_deref().unwrap_or("-");
            for _ in 0..group.count {
                names.push(name.to_owned());
            }
        }
        Some(names)
    }

    pub fn briefs_read(&self) -> Result<BTreeMap<PathBuf, String>, String> {
        let mut texts = BTreeMap::new();
        let mut first_agent: u32 = 1;
        for group in &self.groups {
            let slot = &group.slot;
            let label = match &slot.name {
                Some(name) => format!("agent \"{name}\""),
                None => format!("agent {first_agent}"),
            };
            if let Some(brief) = &slot.brief
                && !texts.contains_key(brief)
            {
                if let Ok(metadata) = std::fs::symlink_metadata(brief) {
                    if metadata.file_type().is_symlink() {
                        return Err(format!(
                            "{} is a symlink; give {label} a regular UTF-8 brief file",
                            brief.display()
                        ));
                    }
                    if !metadata.file_type().is_file() {
                        return Err(format!(
                            "{} is not a regular file; give {label} a regular UTF-8 brief file",
                            brief.display()
                        ));
                    }
                }
                let text = text_read(brief)
                    .map_err(|error| format!("{error}; give {label} a readable UTF-8 brief"))?;
                if text.trim().is_empty() {
                    return Err(format!(
                        "{} is blank; write the brief of {label} in it",
                        brief.display()
                    ));
                }
                texts.insert(brief.clone(), text);
            }
            first_agent = first_agent.saturating_add(group.count);
        }
        Ok(texts)
    }

    pub fn restart_window(&self) -> Duration {
        let Ok(duration) =
            Duration::try_from_secs_f64(DEFAULT_RESTART_WINDOW_MINUTES * SECONDS_PER_MINUTE)
        else {
            unreachable!("validated restart_window_minutes converts to Duration");
        };
        assert!(!duration.is_zero(), "validated restart_window is non-zero");
        duration
    }

    pub fn continue_min(&self) -> Duration {
        Duration::from_secs_f64(DEFAULT_CONTINUE_MINUTES_MIN * SECONDS_PER_MINUTE)
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.minutes * SECONDS_PER_MINUTE)
    }

    pub fn runner_for_agent(&self, agent: u32) -> NativeRunner<'_> {
        let slot = self.slot(agent);
        NativeRunner {
            provider: slot.provider,
            configured_provider: slot.configured_provider,
            model: &slot.model,
            reasoning_effort: &slot.reasoning_effort,
            api_base: &slot.api_base,
            account: self.account_for_agent(agent),
            auth_file: &slot.auth_file,
            max_output_tokens: slot.max_output_tokens,
            context_window_tokens: slot.context_window_tokens,
            allow_host_network: slot.allow_host_network,
        }
    }

    pub fn prices_for_agent(&self, agent: u32) -> &Prices {
        &self.slot(agent).prices
    }

    pub fn model_for_agent(&self, agent: u32) -> &str {
        &self.slot(agent).model
    }

    pub fn account_for_agent(&self, agent: u32) -> &str {
        &self.slot(agent).account
    }

    pub fn context_window_for_agent(&self, agent: u32) -> u64 {
        self.slot(agent).context_window_tokens
    }

    pub fn agent_config(&self, native: &NativeRunner<'_>) -> Value {
        let mut config = self.agent.clone();
        config.insert(
            "context_window_tokens".to_owned(),
            Value::from(native.context_window_tokens),
        );
        if let Some(provider) = native.configured_provider {
            config.insert("provider".to_owned(), Value::from(provider.as_str()));
        } else if native.provider != Provider::OpenAiResponses {
            config.insert("provider".to_owned(), Value::from(native.provider.as_str()));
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
            config.insert(
                "auth_file".to_owned(),
                Value::from(native.auth_file.display().to_string()),
            );
        }
        Value::Object(config)
    }

    fn slot_matches_top_defaults(&self, slot: &AgentSlot) -> bool {
        let top_provider = self.provider.unwrap_or_default();
        let top_account = self
            .account
            .as_deref()
            .unwrap_or_else(|| default_account_for_provider(top_provider));
        let Some(top_model) = self.model.as_deref() else {
            return false;
        };
        let Some(top_prices) = self.prices.as_ref() else {
            return false;
        };
        slot.name.is_none()
            && slot.brief.is_none()
            && slot.provider == top_provider
            && slot.model == top_model
            && &slot.prices == top_prices
            && slot.account == top_account
            && slot.reasoning_effort == self.reasoning_effort
            && slot.api_base == self.api_base
            && slot.max_output_tokens == self.max_output_tokens
            && slot.allow_host_network == self.allow_host_network.unwrap_or(false)
    }

    pub fn to_json_value(&self, run: &Path) -> Value {
        let top_provider = self.provider.unwrap_or_default();
        let top_account = self
            .account
            .as_deref()
            .unwrap_or_else(|| default_account_for_provider(top_provider));
        let mut obj = Map::new();
        obj.insert(
            "package".to_owned(),
            Value::String(format_config_path(
                &self.package,
                Some(&self.package_raw),
                run,
            )),
        );
        if let Some(provider) = self.provider {
            obj.insert(
                "provider".to_owned(),
                Value::String(provider.as_str().to_owned()),
            );
        }
        if let Some(model) = &self.model {
            obj.insert("model".to_owned(), Value::String(model.clone()));
        }
        if let Some(account) = &self.account {
            obj.insert("account".to_owned(), Value::String(account.clone()));
        }
        if self.reasoning_effort_configured || self.reasoning_effort != DEFAULT_REASONING_EFFORT {
            obj.insert(
                "reasoning_effort".to_owned(),
                Value::String(self.reasoning_effort.clone()),
            );
        }
        if self.api_base_configured || self.api_base != top_provider.default_api_base() {
            obj.insert("api_base".to_owned(), Value::String(self.api_base.clone()));
        }
        if self.max_output_tokens_configured
            && let Some(tokens) = self.max_output_tokens
        {
            obj.insert("max_output_tokens".to_owned(), Value::from(tokens));
        }
        obj.insert("minutes".to_owned(), json!(self.minutes));
        obj.insert("budget_dollars".to_owned(), json!(self.budget_dollars));
        if let Some(prices) = &self.prices {
            obj.insert("prices".to_owned(), json!(prices));
        }
        if self.isolated {
            obj.insert("isolated".to_owned(), Value::Bool(true));
        }
        if self.sandbox != SandboxMode::Bwrap {
            obj.insert("sandbox".to_owned(), json!(self.sandbox));
        }
        if let Some(allow_host_network) = self.allow_host_network {
            obj.insert(
                "allow_host_network".to_owned(),
                Value::Bool(allow_host_network),
            );
        }
        if self.judge_concurrency != DEFAULT_JUDGE_CONCURRENCY {
            obj.insert(
                "judge_concurrency".to_owned(),
                Value::from(self.judge_concurrency),
            );
        }
        if let Some(bytes) = self.agent_memory_bytes {
            obj.insert("agent_memory_bytes".to_owned(), Value::from(bytes));
        }
        if self.bash_timeout_seconds_configured
            || self.bash_timeout_seconds != DEFAULT_BASH_TIMEOUT_SECONDS
        {
            obj.insert(
                "bash_timeout_seconds".to_owned(),
                Value::from(self.bash_timeout_seconds),
            );
        }
        if let Some(tokens) = self.context_window_tokens_override {
            obj.insert("context_window_tokens".to_owned(), Value::from(tokens));
        }

        let keep_count = !self.agents_is_list
            && self
                .groups
                .iter()
                .all(|group| self.slot_matches_top_defaults(&group.slot));
        if keep_count {
            obj.insert("agents".to_owned(), Value::from(self.agents));
        } else {
            let mut specs: Vec<(Map<String, Value>, u32)> = Vec::new();
            for group in &self.groups {
                let slot = &group.slot;
                let switched = slot.provider != top_provider;
                let mut spec = Map::new();
                if let Some(name) = &slot.name {
                    spec.insert("name".to_owned(), Value::String(name.clone()));
                }
                if switched || slot.configured_provider.is_some() && self.provider.is_none() {
                    spec.insert(
                        "provider".to_owned(),
                        Value::String(slot.provider.as_str().to_owned()),
                    );
                }
                if switched || self.model.as_deref() != Some(slot.model.as_str()) {
                    spec.insert("model".to_owned(), Value::String(slot.model.clone()));
                }
                let expected_account = if switched {
                    default_account_for_provider(slot.provider)
                } else {
                    top_account
                };
                if slot.account != expected_account {
                    spec.insert("account".to_owned(), Value::String(slot.account.clone()));
                }
                if self.prices.as_ref() != Some(&slot.prices) {
                    spec.insert("prices".to_owned(), json!(slot.prices));
                }
                if slot.reasoning_effort != self.reasoning_effort {
                    spec.insert(
                        "reasoning_effort".to_owned(),
                        Value::String(slot.reasoning_effort.clone()),
                    );
                }
                let expected_api_base = if switched {
                    slot.provider.default_api_base()
                } else {
                    self.api_base.as_str()
                };
                if slot.api_base != expected_api_base {
                    spec.insert("api_base".to_owned(), Value::String(slot.api_base.clone()));
                }
                let expected_max_output = if switched {
                    if slot.provider == Provider::Anthropic {
                        Some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS)
                    } else {
                        None
                    }
                } else {
                    self.max_output_tokens
                };
                if slot.max_output_tokens != expected_max_output
                    && let Some(tokens) = slot.max_output_tokens
                {
                    spec.insert("max_output_tokens".to_owned(), Value::from(tokens));
                }
                if slot.allow_host_network != self.allow_host_network.unwrap_or(false) {
                    spec.insert(
                        "allow_host_network".to_owned(),
                        Value::Bool(slot.allow_host_network),
                    );
                }
                if let Some(brief) = &slot.brief {
                    spec.insert(
                        "brief".to_owned(),
                        Value::String(format_config_path(brief, slot.brief_raw.as_deref(), run)),
                    );
                }
                if let Some((last_spec, count)) = specs.last_mut()
                    && last_spec == &spec
                {
                    let Some(next) = count.checked_add(group.count) else {
                        unreachable!("serialized agent group counts must not overflow");
                    };
                    *count = next;
                } else {
                    specs.push((spec, group.count));
                }
            }
            let rendered: Vec<Value> = specs
                .into_iter()
                .map(|(mut spec, count)| {
                    if count > 1 {
                        spec.insert("count".to_owned(), Value::from(count));
                    }
                    Value::Object(spec)
                })
                .collect();
            obj.insert("agents".to_owned(), Value::Array(rendered));
        }

        if let Some(relay) = &self.relay {
            let mut relay_obj = Map::new();
            relay_obj.insert(
                "leg_budget_dollars".to_owned(),
                json!(relay.leg_budget_dollars),
            );
            if relay.referee_interval_seconds != DEFAULT_REFEREE_INTERVAL_SECONDS {
                relay_obj.insert(
                    "referee_interval_seconds".to_owned(),
                    Value::from(relay.referee_interval_seconds),
                );
            }
            obj.insert("relay".to_owned(), Value::Object(relay_obj));
        }

        if let Some(judge_proxy) = &self.judge_proxy {
            let mut jp_obj = Map::new();
            for (name, ep) in judge_proxy {
                let mut ep_obj = Map::new();
                ep_obj.insert(
                    "provider".to_owned(),
                    Value::String(ep.provider.as_str().to_owned()),
                );
                if ep.account_configured
                    || ep.auth_account != default_account_for_provider(ep.provider)
                {
                    ep_obj.insert("account".to_owned(), Value::String(ep.auth_account.clone()));
                }
                if ep.api_base_configured || ep.api_base != ep.provider.default_api_base() {
                    ep_obj.insert("api_base".to_owned(), Value::String(ep.api_base.clone()));
                }
                if let Some(timeout) = ep.timeout_seconds {
                    ep_obj.insert("timeout_seconds".to_owned(), Value::from(timeout));
                }
                jp_obj.insert(name.clone(), Value::Object(ep_obj));
            }
            obj.insert("judge_proxy".to_owned(), Value::Object(jp_obj));
        }

        Value::Object(obj)
    }

    pub fn write_to_run(&self, run: &Path) -> Result<(), String> {
        let value = self.to_json_value(run);
        let Ok(mut bytes) = serde_json::to_vec_pretty(&value) else {
            unreachable!("validated run config serializes to JSON");
        };
        bytes.push(b'\n');
        file_write_atomic(&run.join(CONFIG_FILE_NAME), &bytes)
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
        Self::read_with_hint(directory, "")
    }

    pub fn read_for_run(directory: &Path, raw: &Path, run: &Path) -> Result<Self, String> {
        let hint = relative_package_hint(raw, run);
        Self::read_with_hint(directory, &hint)
    }

    fn read_with_hint(directory: &Path, hint: &str) -> Result<Self, String> {
        let directory = directory.canonicalize().map_err(|error| {
            format!(
                "cannot use the package {}: {error}{hint}",
                directory.display()
            )
        })?;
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
            judge,
            record,
        })
    }

    pub fn record_directory(&self) -> PathBuf {
        self.directory.join(RECORD_DIRECTORY_NAME)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_config(value: Value, run: &Path) -> Result<Config, String> {
        let raw: RawConfig = serde_json::from_value(value).map_err(|error| error.to_string())?;
        let config = Config::from_raw(raw, run)?;
        config.check()?;
        Ok(config)
    }

    #[test]
    fn large_agent_counts_stay_run_length_encoded() {
        let run = Path::new("/var/tmp/smenos-rle-unit");
        let base = json!({
            "package": "/var/tmp/smenos-rle-pkg",
            "agents": u32::MAX,
            "model": "model-under-test",
            "minutes": 5.0,
            "budget_dollars": 1.0,
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        });
        let mut config = parse_config(base, run).expect("parse u32::MAX agents count");
        assert_eq!(config.agents, u32::MAX);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.groups[0].count, u32::MAX);
        assert_eq!(config.slot(1).model, "model-under-test");
        assert_eq!(config.slot(u32::MAX).model, "model-under-test");
        assert_eq!(config.to_json_value(run)["agents"], json!(u32::MAX));

        config.slot_mut(2).model = "special-mid".to_owned();
        assert_eq!(config.groups.len(), 3);
        assert_eq!(config.groups[0].count, 1);
        assert_eq!(config.groups[1].count, 1);
        assert_eq!(config.groups[2].count, u32::MAX - 2);
        assert_eq!(config.slot(1).model, "model-under-test");
        assert_eq!(config.slot(2).model, "special-mid");
        assert_eq!(config.slot(3).model, "model-under-test");
        assert_eq!(config.slot(u32::MAX).model, "model-under-test");

        config.slot_mut(u32::MAX).model = "special-last".to_owned();
        assert_eq!(config.groups.len(), 4);
        assert_eq!(config.slot(u32::MAX - 1).model, "model-under-test");
        assert_eq!(config.slot(u32::MAX).model, "special-last");

        let rendered = config.to_json_value(run);
        assert_eq!(
            rendered["agents"],
            json!([
                {},
                { "model": "special-mid" },
                { "count": u32::MAX - 3 },
                { "model": "special-last" }
            ])
        );

        config.slot_mut(2).model = "model-under-test".to_owned();
        config.slot_mut(u32::MAX).model = "model-under-test".to_owned();
        assert_eq!(config.to_json_value(run)["agents"], json!(u32::MAX));
    }

    #[test]
    fn large_agent_specs_overflow_without_expanding() {
        let run = Path::new("/var/tmp/smenos-rle-overflow");
        let overflow = json!({
            "package": "/var/tmp/smenos-rle-pkg",
            "agents": [
                { "name": "scout", "count": u32::MAX },
                { "name": "builder", "count": 1 }
            ],
            "model": "model-under-test",
            "minutes": 5.0,
            "budget_dollars": 1.0,
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        });
        let error = parse_config(overflow, run).err().expect("refuse overflow");
        assert!(
            error.contains("total agent count exceeds maximum supported count"),
            "{error}"
        );

        let max_spec = json!({
            "package": "/var/tmp/smenos-rle-pkg",
            "agents": [
                { "name": "scout", "count": u32::MAX }
            ],
            "model": "model-under-test",
            "minutes": 5.0,
            "budget_dollars": 1.0,
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        });
        let config = parse_config(max_spec, run).expect("parse u32::MAX spec");
        assert_eq!(config.agents, u32::MAX);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.slot_name(1), Some("scout"));
        assert_eq!(config.slot_name(u32::MAX), Some("scout"));
        assert!(config.briefs_read().expect("read empty briefs").is_empty());
        assert_eq!(
            config.to_json_value(run)["agents"],
            json!([{ "name": "scout", "count": u32::MAX }])
        );
    }
}
