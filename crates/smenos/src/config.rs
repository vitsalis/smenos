mod validation;

use crate::auth::{default_account_for_provider, resolve_account_auth_file, validate_account_name};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
pub(crate) use validation::duration_fits_instant;
use validation::validate_judge_proxy_name;
pub use validation::{
    clean_absolute_path, prices_check, relative_package_hint, relative_path_between,
    resolve_cli_path, resolve_config_path, validate_agent_name,
};

pub const CONFIG_FILE_NAME: &str = "config.json";
pub const JOURNAL_FILE_NAME: &str = "journal.jsonl";
pub const CONTROL_SOCKET_FILE_NAME: &str = "control.sock";
pub const BIN_DIRECTORY_NAME: &str = "bin";
pub const AGENTS_DIRECTORY_NAME: &str = "agents";
pub const PROXY_USAGE_DIRECTORY_NAME: &str = "proxy-usage";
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
pub(crate) const JUDGE_PROXY_NAME_MAX_LEN: usize = 64;
pub const PROBLEM_FILE_NAME: &str = "problem.md";
pub const JUDGE_FILE_NAME: &str = "judge.json";
pub(crate) const SECONDS_PER_MINUTE: f64 = 60.0;
pub const DEFAULT_REASONING_EFFORT: &str = "high";
pub const DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS: u64 = 32_768;
pub const ANTHROPIC_DEFAULT_CACHE_WRITE_MULTIPLIER: f64 = 1.25;
pub const DEFAULT_RESTARTS_MAX: u32 = 3;
pub const DEFAULT_RESTART_WINDOW_SECONDS: u64 = 3_600;
pub const RESTART_WINDOW: Duration = Duration::from_secs(DEFAULT_RESTART_WINDOW_SECONDS);
pub const DEFAULT_CONTINUE_MINUTES_MIN: f64 = 2.0;
pub const DEFAULT_CONTINUE_WAIT_SECONDS: u64 = 10;
pub const DEFAULT_JUDGE_CONCURRENCY: u32 = 1;
pub const DEFAULT_MAX_SUBMISSION_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_MAX_SUBMISSION_FILES: usize = 64;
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

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    Bwrap,
    None,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
    pub output: f64,
}

impl Prices {
    pub fn resolved_for_provider(&self, provider: Provider) -> Self {
        let cache_write = match self.cache_write {
            Some(value) => Some(value),
            None if provider == Provider::Anthropic => {
                Some(ANTHROPIC_DEFAULT_CACHE_WRITE_MULTIPLIER * self.input)
            }
            None => None,
        };
        Self {
            input: self.input,
            cached_input: self.cached_input,
            cache_write,
            output: self.output,
        }
    }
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

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawAgentSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provider: Option<Provider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prices: Option<Prices>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) api_base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) allow_host_network: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) brief: Option<PathBuf>,
}

impl RawAgentSpec {
    fn is_empty_fields(&self) -> bool {
        self.name.is_none()
            && self.provider.is_none()
            && self.account.is_none()
            && self.model.is_none()
            && self.prices.is_none()
            && self.reasoning_effort.is_none()
            && self.api_base.is_none()
            && self.max_output_tokens.is_none()
            && self.allow_host_network.is_none()
            && self.brief.is_none()
    }

    fn same_fields(&self, other: &Self) -> bool {
        self.name == other.name
            && self.provider == other.provider
            && self.account == other.account
            && self.model == other.model
            && self.prices == other.prices
            && self.reasoning_effort == other.reasoning_effort
            && self.api_base == other.api_base
            && self.max_output_tokens == other.max_output_tokens
            && self.allow_host_network == other.allow_host_network
            && self.brief == other.brief
    }
}

#[derive(Clone, Debug, PartialEq)]
enum RawAgents {
    Count(u32),
    Specs(Vec<RawAgentSpec>),
}

impl Serialize for RawAgents {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            RawAgents::Count(count) => count.serialize(serializer),
            RawAgents::Specs(specs) => specs.serialize(serializer),
        }
    }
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
    pub prices_raw: Prices,
    pub allow_host_network: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentGroup {
    pub slot: AgentSlot,
    pub count: u32,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawJudgeProxy {
    #[serde(default)]
    provider: Provider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_seconds: Option<u64>,
}

#[derive(Clone)]
pub struct JudgeProxy {
    pub provider: Provider,
    pub api_base: String,
    pub auth_account: String,
    pub auth_file: PathBuf,
    pub timeout_seconds: Option<u64>,
}

fn default_referee_interval_seconds() -> u64 {
    DEFAULT_REFEREE_INTERVAL_SECONDS
}

fn is_default_referee_interval_seconds(value: &u64) -> bool {
    *value == DEFAULT_REFEREE_INTERVAL_SECONDS
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Relay {
    pub leg_budget_dollars: f64,
    #[serde(
        default = "default_referee_interval_seconds",
        skip_serializing_if = "is_default_referee_interval_seconds"
    )]
    pub referee_interval_seconds: u64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    package: PathBuf,
    agents: RawAgents,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<Provider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    minutes: f64,
    budget_dollars: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    isolated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sandbox: Option<SandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allow_host_network: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    judge_concurrency: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_submission_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_submission_files: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prices: Option<Prices>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    judge_proxy: Option<BTreeMap<String, RawJudgeProxy>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relay: Option<Relay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bash_timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_window_tokens: Option<u64>,
}

#[derive(Clone)]
pub struct Config {
    raw: RawConfig,
    raw_agents_was_list: bool,
    pub package: PathBuf,
    pub agents: u32,
    pub groups: Vec<AgentGroup>,
    pub provider: Option<Provider>,
    pub model: Option<String>,
    pub reasoning_effort: String,
    pub api_base: String,
    pub account: Option<String>,
    pub max_output_tokens: Option<u64>,
    pub minutes: f64,
    pub budget_dollars: f64,
    pub isolated: bool,
    pub sandbox: SandboxMode,
    pub allow_host_network: Option<bool>,
    pub judge_concurrency: u32,
    pub max_submission_bytes: u64,
    pub max_submission_files: usize,
    pub prices: Option<Prices>,
    pub agent_memory_bytes: Option<u64>,
    pub judge_proxy: Option<BTreeMap<String, JudgeProxy>>,
    pub relay: Option<Relay>,
    pub bash_timeout_seconds: u64,
    pub context_window_tokens_override: Option<u64>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageLimits {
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
    preflight: Option<StageLimits>,
    #[serde(default)]
    recheck: Option<StageLimits>,
    objective: RawObjective,
    time_limit_seconds: u64,
    memory_bytes: u64,
}

#[derive(Clone)]
pub struct Judge {
    pub limits: StageLimits,
    pub sandbox: SandboxMode,
    pub mount_results: bool,
    pub preflight: Option<StageLimits>,
    pub recheck: Option<StageLimits>,
    pub objective: Objective,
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

const CONFIG_READ_BYTES_MAX: u64 = 64 * 1024 * 1024;

pub fn file_read(path: &Path) -> Result<Vec<u8>, String> {
    crate::fs_safe::read_regular_capped(path, CONFIG_READ_BYTES_MAX)
}

pub fn text_read(path: &Path) -> Result<String, String> {
    String::from_utf8(file_read(path)?).map_err(|_| format!("{} is not UTF-8 text", path.display()))
}

pub fn file_write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    crate::fs_safe::file_write_atomic(path, bytes)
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

pub fn is_valid_judge_proxy_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= JUDGE_PROXY_NAME_MAX_LEN
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_' || *byte == b'-'
        })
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
        let saved_raw = raw.clone();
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
        let judge_concurrency = raw.judge_concurrency.unwrap_or(DEFAULT_JUDGE_CONCURRENCY);
        let max_submission_bytes = raw
            .max_submission_bytes
            .unwrap_or(DEFAULT_MAX_SUBMISSION_BYTES);
        let max_submission_files = raw
            .max_submission_files
            .unwrap_or(DEFAULT_MAX_SUBMISSION_FILES);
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

        let (raw_agents_was_list, agents, groups) = match raw.agents {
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
                let Some(prices_raw) = raw.prices.as_ref() else {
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
                    provider: top_provider,
                    configured_provider: raw.provider,
                    model: model.clone(),
                    reasoning_effort: reasoning_effort.clone(),
                    api_base: api_base.clone(),
                    account: top_account.clone(),
                    auth_file: top_auth_file.clone(),
                    max_output_tokens,
                    context_window_tokens,
                    prices: prices_raw.resolved_for_provider(top_provider),
                    prices_raw: prices_raw.clone(),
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
                    let prices_raw = match spec.prices.or_else(|| raw.prices.clone()) {
                        Some(prices) => prices,
                        None => {
                            return Err(format!(
                                "{label} has no prices and top-level prices is omitted; give prices on the agent entry or at top level"
                            ));
                        }
                    };
                    let prices = prices_raw.resolved_for_provider(spec_provider);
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
                    let brief = match spec.brief {
                        Some(raw_path) => Some(resolve_config_path(
                            &raw_path,
                            run,
                            &format!("the brief of {label}"),
                        )?),
                        None => None,
                    };
                    let slot = AgentSlot {
                        name: spec.name,
                        brief,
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
                        prices_raw,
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
                    let ep_account = match raw_ep.account {
                        Some(account) => {
                            validate_account_name(&account)
                                .map_err(|error| format!("judge_proxy.{name}: {error}"))?;
                            account
                        }
                        None => default_account_for_provider(raw_ep.provider).to_owned(),
                    };
                    let ep_auth_file = resolve_account_auth_file(&ep_account)?;
                    let ep_api_base = raw_ep
                        .api_base
                        .unwrap_or_else(|| raw_ep.provider.default_api_base().to_owned());
                    endpoints.insert(
                        name,
                        JudgeProxy {
                            provider: raw_ep.provider,
                            api_base: ep_api_base,
                            auth_account: ep_account,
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
            raw: saved_raw,
            raw_agents_was_list,
            package,
            agents,
            groups,
            provider: raw.provider,
            model: raw.model,
            reasoning_effort,
            api_base,
            account: raw.account,
            max_output_tokens,
            minutes: raw.minutes,
            budget_dollars: raw.budget_dollars,
            isolated: raw.isolated,
            sandbox,
            allow_host_network: raw.allow_host_network,
            judge_concurrency,
            max_submission_bytes,
            max_submission_files,
            prices: raw.prices,
            agent_memory_bytes: raw.agent_memory_bytes,
            judge_proxy,
            relay: raw.relay,
            bash_timeout_seconds,
            context_window_tokens_override,
        })
    }

    pub fn package_raw(&self) -> &Path {
        &self.raw.package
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

    pub(crate) fn slot_mut(&mut self, agent: u32) -> &mut AgentSlot {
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

    pub(crate) fn set_extended_limits(
        &mut self,
        budget_dollars: Option<f64>,
        judge_concurrency: Option<u32>,
    ) {
        if let Some(budget) = budget_dollars {
            self.budget_dollars = budget;
            self.raw.budget_dollars = budget;
        }
        if let Some(concurrency) = judge_concurrency {
            self.judge_concurrency = concurrency;
            self.raw.judge_concurrency =
                (concurrency != DEFAULT_JUDGE_CONCURRENCY).then_some(concurrency);
        }
    }

    pub(crate) fn update_raw_slot(&mut self, agent: u32, f: impl FnOnce(&mut RawAgentSpec)) {
        assert!(
            agent >= 1 && agent <= self.agents,
            "agent {agent} is out of range 1..={}",
            self.agents
        );
        if let RawAgents::Count(total) = self.raw.agents {
            let mut specs = Vec::with_capacity(3);
            let before = agent - 1;
            let after = total - agent;
            if before > 0 {
                specs.push(RawAgentSpec {
                    count: (before > 1).then_some(before),
                    ..RawAgentSpec::default()
                });
            }
            let target_idx = specs.len();
            specs.push(RawAgentSpec::default());
            if after > 0 {
                specs.push(RawAgentSpec {
                    count: (after > 1).then_some(after),
                    ..RawAgentSpec::default()
                });
            }
            f(&mut specs[target_idx]);
            self.raw.agents = RawAgents::Specs(specs);
            self.coalesce_raw_and_groups();
            return;
        }
        let RawAgents::Specs(specs) = &mut self.raw.agents else {
            unreachable!("Count handled above");
        };
        let mut remaining = agent - 1;
        let mut found = None;
        for (index, spec) in specs.iter().enumerate() {
            let count = spec.count.unwrap_or(1);
            assert!(count >= 1, "raw agent spec count must be at least 1");
            if remaining < count {
                found = Some((index, remaining, count));
                break;
            }
            remaining -= count;
        }
        let Some((index, offset, total)) = found else {
            unreachable!("agent {agent} must fall within validated raw specs");
        };
        let target_idx = if total == 1 {
            index
        } else {
            let before = offset;
            let after = total - offset - 1;
            let mut base = specs[index].clone();
            base.count = None;
            let mut replacement = Vec::with_capacity(3);
            if before > 0 {
                let mut head = base.clone();
                head.count = (before > 1).then_some(before);
                replacement.push(head);
            }
            let target_offset = replacement.len();
            replacement.push(base.clone());
            if after > 0 {
                let mut tail = base;
                tail.count = (after > 1).then_some(after);
                replacement.push(tail);
            }
            specs.splice(index..=index, replacement);
            index + target_offset
        };
        f(&mut specs[target_idx]);
        self.coalesce_raw_and_groups();
    }

    fn coalesce_raw_and_groups(&mut self) {
        let mut merged_groups: Vec<AgentGroup> = Vec::with_capacity(self.groups.len());
        for group in self.groups.drain(..) {
            if let Some(last) = merged_groups.last_mut()
                && last.slot == group.slot
            {
                let Some(next) = last.count.checked_add(group.count) else {
                    unreachable!("coalesced agent group counts must not overflow");
                };
                last.count = next;
            } else {
                merged_groups.push(group);
            }
        }
        self.groups = merged_groups;

        let RawAgents::Specs(specs) = &mut self.raw.agents else {
            return;
        };
        let mut merged: Vec<RawAgentSpec> = Vec::with_capacity(specs.len());
        for spec in specs.drain(..) {
            let count = spec.count.unwrap_or(1);
            if let Some(last) = merged.last_mut()
                && last.same_fields(&spec)
            {
                let prev_count = last.count.unwrap_or(1);
                let Some(next) = prev_count.checked_add(count) else {
                    unreachable!("coalesced raw agent spec counts must not overflow");
                };
                last.count = (next > 1).then_some(next);
            } else {
                merged.push(spec);
            }
        }
        if !self.raw_agents_was_list && merged.len() == 1 && merged[0].is_empty_fields() {
            self.raw.agents = RawAgents::Count(self.agents);
        } else {
            *specs = merged;
        }
    }

    pub fn slot_name(&self, agent: u32) -> Option<&str> {
        self.slot(agent).name.as_deref()
    }

    pub fn agent_names(&self) -> Vec<Option<String>> {
        let mut names = Vec::with_capacity(self.agents as usize);
        for group in &self.groups {
            for _ in 0..group.count {
                names.push(group.slot.name.clone());
            }
        }
        names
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

    pub fn agent_config(
        &self,
        native: &NativeRunner<'_>,
        proxy_socket: Option<&Path>,
    ) -> agent::SessionConfig {
        let configured_provider = native
            .configured_provider
            .or_else(|| (native.provider != Provider::OpenAiResponses).then_some(native.provider));
        let credentials = match proxy_socket {
            Some(socket) => agent::Credentials::ProxySocket(socket.to_path_buf()),
            None => agent::Credentials::AuthFile(native.auth_file.to_path_buf()),
        };
        agent::SessionConfig {
            configured_provider,
            provider: native.provider,
            model: native.model.to_owned(),
            reasoning_effort: native.reasoning_effort.to_owned(),
            max_output_tokens: native.max_output_tokens,
            workdir: PathBuf::from(crate::supervise::WORK_DIRECTORY_NAME),
            api_base: native.api_base.to_owned(),
            credentials,
            bash_timeout_seconds: self.bash_timeout_seconds,
            bash_timeout_seconds_max: self.bash_timeout_seconds.max(MIN_BASH_TIMEOUT_SECONDS_MAX),
            bash_output_bytes_max: DEFAULT_BASH_OUTPUT_BYTES_MAX,
            context_window_tokens: native.context_window_tokens,
            model_call_seconds_max: DEFAULT_MODEL_CALL_SECONDS_MAX,
            retries: DEFAULT_RETRIES,
            retry_wait_seconds: DEFAULT_RETRY_WAIT_SECONDS,
            refusals_max: DEFAULT_REFUSALS_MAX,
        }
    }

    pub fn to_json_value(&self) -> Value {
        let Ok(value) = serde_json::to_value(&self.raw) else {
            unreachable!("validated RawConfig serializes to JSON");
        };
        value
    }

    pub fn write_to_run(&self, run: &Path) -> Result<(), String> {
        let value = self.to_json_value();
        let Ok(mut bytes) = serde_json::to_vec_pretty(&value) else {
            unreachable!("validated run config serializes to JSON");
        };
        bytes.push(b'\n');
        file_write_atomic(&run.join(CONFIG_FILE_NAME), &bytes)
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
        let judge = raw_judge.into_judge(&judge_path)?;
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
