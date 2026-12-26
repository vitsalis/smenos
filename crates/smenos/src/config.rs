mod manifest;
mod validation;

use crate::auth::{
    accounts_root, default_account_for_provider, resolve_account_auth_file, validate_account_name,
};
pub use crate::fs_safe::file_write_atomic;
use crate::fs_safe::{
    copy_regular_file, create_dir_all_regular, open_dir_nofollow, read_dir_at, read_regular_capped,
    read_regular_nofollow,
};
use crate::session_dir::paths_overlap;
pub use manifest::{BatonMode, Judge, MetricSpec, Objective, Package, RefereeSpec, Requires};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
pub(crate) use validation::duration_fits_instant;
pub use validation::{
    clean_absolute_path, prices_check, relative_package_hint, relative_path_between,
    resolve_cli_path, resolve_config_path, validate_agent_name, validate_metric_name,
    validate_role_name,
};

pub const CONFIG_FILE_NAME: &str = "config.json";
pub const MANIFEST_FILE_NAME: &str = "manifest.json";
pub const BRIEF_FILE_NAME: &str = "brief.md";
pub const ROLES_DIRECTORY_NAME: &str = "roles";
pub const PUBLIC_DIRECTORY_NAME: &str = "public";
pub const WORKSPACE_DIRECTORY_NAME: &str = "workspace";
pub const BASELINE_DIRECTORY_NAME: &str = "baseline";
pub const JUDGE_DIRECTORY_NAME: &str = "judge";
pub const REFEREE_DIRECTORY_NAME: &str = "referee";
pub const REJECTED_FILE_NAME: &str = "rejected.json";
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
pub const SUBMIT_COMMAND: &str = "submit";
pub const RESULTS_COMMAND: &str = "results";
pub const RUN_VARIABLE: &str = "SMENOS_RUN";
pub const AGENT_VARIABLE: &str = "SMENOS_AGENT";
pub const SUBMISSION_VARIABLE: &str = "SMENOS_SUBMISSION";
pub const BATON_VARIABLE: &str = "SMENOS_BATON";
pub const PACKAGE_VARIABLE: &str = "PACKAGE";
pub const PROXY_SOCKET_VARIABLE: &str = "SMENOS_PROXY_SOCKET";
pub const JUDGE_MODEL_VARIABLE: &str = "SMENOS_JUDGE_MODEL";
pub const JUDGE_PROVIDER_VARIABLE: &str = "SMENOS_JUDGE_PROVIDER";
pub const TEST_AGENT_PROGRAM_VARIABLE: &str = "SMENOS_TEST_AGENT_PROGRAM";
pub const TEST_CONTINUE_WAIT_SECONDS_VARIABLE: &str = "SMENOS_TEST_CONTINUE_WAIT_SECONDS";
pub const DEFAULT_CHECK_EVERY_TURNS: u64 = 25;
pub const DEFAULT_REFEREE_TIME_LIMIT_SECONDS: u64 = 60;
pub const DEFAULT_REFEREE_MEMORY_BYTES: u64 = 536_870_912;
pub const WRAP_UP_FRACTION: f64 = 0.85;
pub const RELAY_PLATEAU_THRESHOLD: u8 = 80;
pub const RELAY_REFEREE_REASONING_EFFORT: &str = "medium";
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
const CONFIG_READ_BYTES_MAX: u64 = 64 * 1024 * 1024;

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

#[derive(Clone, Debug, PartialEq)]
pub struct ModelSpec {
    pub provider: Provider,
    pub configured_provider: Option<Provider>,
    pub model: String,
    pub reasoning_effort: String,
    pub api_base: String,
    pub api_base_configured: bool,
    pub account: String,
    pub account_configured: bool,
    pub auth_file: PathBuf,
    pub max_output_tokens: Option<u64>,
    pub prices: Prices,
    pub prices_raw: Prices,
    pub timeout_seconds: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawModelSpecObj {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<Provider>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prices: Option<Prices>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    timeout_seconds: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
enum RawModelSpec {
    Short(String),
    Object(RawModelSpecObj),
}

impl Serialize for RawModelSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            RawModelSpec::Short(model) => model.serialize(serializer),
            RawModelSpec::Object(obj) => obj.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for RawModelSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        match value {
            Value::String(model) => Ok(RawModelSpec::Short(model)),
            Value::Object(_) => RawModelSpecObj::deserialize(value)
                .map(RawModelSpec::Object)
                .map_err(serde::de::Error::custom),
            _ => Err(serde::de::Error::custom(
                "model spec must be a model name string or a model specification object",
            )),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawAgentSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) baton: Option<BatonMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) leg_dollars: Option<f64>,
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
    fn same_fields(&self, other: &Self) -> bool {
        self.name == other.name
            && self.role == other.role
            && self.baton == other.baton
            && self.leg_dollars == other.leg_dollars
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
    pub role: Option<String>,
    pub baton: Option<BatonMode>,
    pub leg_dollars: Option<f64>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    judge_model: Option<RawModelSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    judge_budget_dollars: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    referee_model: Option<RawModelSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    leg_dollars: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stall_dollars: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    baton: Option<BatonMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    referee: Option<RefereeSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sandbox: Option<SandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allow_host_network: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_submission_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_submission_files: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prices: Option<Prices>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_cpus: Option<f64>,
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
    pub judge_model: Option<ModelSpec>,
    pub judge_budget_dollars: Option<f64>,
    pub referee_model: Option<ModelSpec>,
    pub leg_dollars: Option<f64>,
    pub stall_dollars: Option<f64>,
    pub baton: Option<BatonMode>,
    pub referee: Option<RefereeSpec>,
    pub sandbox: SandboxMode,
    pub allow_host_network: Option<bool>,
    pub max_submission_bytes: u64,
    pub max_submission_files: usize,
    pub prices: Option<Prices>,
    pub agent_memory_bytes: Option<u64>,
    pub agent_cpus: Option<f64>,
    pub bash_timeout_seconds: u64,
    pub context_window_tokens_override: Option<u64>,
}

pub fn file_read(path: &Path) -> Result<Vec<u8>, String> {
    read_regular_capped(path, CONFIG_READ_BYTES_MAX)
}

pub fn directory_create(path: &Path) -> Result<(), String> {
    create_dir_all_regular(path)
}

pub fn files_regular(directory: &Path) -> Result<Vec<String>, String> {
    let dir_fd = open_dir_nofollow(directory)?;
    let unreadable = |error| format!("cannot read {}: {error}", directory.display());
    let mut names = Vec::new();
    for entry in read_dir_at(&dir_fd, directory)? {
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
        copy_regular_file(&from.join(name), &to.join(name))?;
    }
    Ok(())
}

pub fn scrub_proxy_env(command: &mut std::process::Command) {
    command
        .env_remove(PROXY_SOCKET_VARIABLE)
        .env_remove(JUDGE_MODEL_VARIABLE)
        .env_remove(JUDGE_PROVIDER_VARIABLE)
        .env_remove(TEST_AGENT_PROGRAM_VARIABLE)
        .env_remove(TEST_CONTINUE_WAIT_SECONDS_VARIABLE);
}

struct ResolvedProviderFields {
    account: String,
    auth_file: PathBuf,
    api_base: String,
    max_output_tokens: Option<u64>,
    reasoning_effort: String,
}

struct TopModelDefaults<'a> {
    top_provider: Provider,
    raw_provider: Option<Provider>,
    top_account: &'a str,
    top_api_base: &'a str,
    top_max_output_tokens: Option<u64>,
    top_reasoning_effort: &'a str,
    top_prices: Option<&'a Prices>,
}

impl TopModelDefaults<'_> {
    fn resolve_fields(
        &self,
        label: &str,
        provider: Provider,
        account: Option<String>,
        api_base: Option<String>,
        max_output_tokens: Option<u64>,
        reasoning_effort: Option<String>,
    ) -> Result<ResolvedProviderFields, String> {
        let switched = provider != self.top_provider;
        let account = match account {
            Some(account) => {
                validate_account_name(&account).map_err(|error| format!("{label}: {error}"))?;
                account
            }
            None if switched => default_account_for_provider(provider).to_owned(),
            None => self.top_account.to_owned(),
        };
        let auth_file = resolve_account_auth_file(&account)?;
        let api_base = match api_base {
            Some(base) => base,
            None if switched => provider.default_api_base().to_owned(),
            None => self.top_api_base.to_owned(),
        };
        let max_output_tokens = match max_output_tokens {
            Some(tokens) => Some(tokens),
            None if switched && provider == Provider::Anthropic => {
                Some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS)
            }
            None if switched => None,
            None => self.top_max_output_tokens,
        };
        let reasoning_effort =
            reasoning_effort.unwrap_or_else(|| self.top_reasoning_effort.to_owned());
        Ok(ResolvedProviderFields {
            account,
            auth_file,
            api_base,
            max_output_tokens,
            reasoning_effort,
        })
    }
}

fn resolve_model_spec(
    raw_spec: RawModelSpec,
    field_name: &str,
    defaults: &TopModelDefaults<'_>,
) -> Result<ModelSpec, String> {
    let obj = match raw_spec {
        RawModelSpec::Short(model) => RawModelSpecObj {
            provider: None,
            account: None,
            model,
            prices: None,
            reasoning_effort: None,
            api_base: None,
            max_output_tokens: None,
            timeout_seconds: None,
        },
        RawModelSpec::Object(obj) => obj,
    };
    let provider = obj.provider.unwrap_or(defaults.top_provider);
    let configured_provider = obj.provider.or(defaults.raw_provider);
    let prices_raw = match obj.prices.or_else(|| defaults.top_prices.cloned()) {
        Some(prices) => prices,
        None => {
            return Err(format!(
                "{field_name} has no prices and top-level prices is omitted; give {field_name}.prices or top-level prices"
            ));
        }
    };
    let prices = prices_raw.resolved_for_provider(provider);
    let account_configured = obj.account.is_some();
    let api_base_configured = obj.api_base.is_some();
    let resolved = defaults.resolve_fields(
        field_name,
        provider,
        obj.account,
        obj.api_base,
        obj.max_output_tokens,
        obj.reasoning_effort,
    )?;
    Ok(ModelSpec {
        provider,
        configured_provider,
        model: obj.model,
        reasoning_effort: resolved.reasoning_effort,
        api_base: resolved.api_base,
        api_base_configured,
        account: resolved.account,
        account_configured,
        auth_file: resolved.auth_file,
        max_output_tokens: resolved.max_output_tokens,
        prices,
        prices_raw,
        timeout_seconds: obj.timeout_seconds,
    })
}

fn split_rle_slot<T: Clone>(
    items: &mut Vec<T>,
    agent: u32,
    total_agents: u32,
    get_count: impl Fn(&T) -> u32,
    set_count: impl Fn(&mut T, u32),
) -> &mut T {
    assert!(
        agent >= 1 && agent <= total_agents,
        "agent {agent} is out of range 1..={total_agents}"
    );
    let mut remaining = agent - 1;
    let mut found = None;
    for (index, item) in items.iter().enumerate() {
        let count = get_count(item);
        assert!(count >= 1, "agent group count must be at least 1");
        if remaining < count {
            found = Some((index, remaining, count));
            break;
        }
        remaining -= count;
    }
    let Some((index, offset, total)) = found else {
        unreachable!("agent {agent} must fall within validated groups");
    };
    if total == 1 {
        return &mut items[index];
    }
    let before = offset;
    let after = total - offset - 1;
    let base = items[index].clone();
    let mut replacement = Vec::with_capacity(3);
    if before > 0 {
        let mut head = base.clone();
        set_count(&mut head, before);
        replacement.push(head);
    }
    let target_offset = replacement.len();
    let mut middle = base.clone();
    set_count(&mut middle, 1);
    replacement.push(middle);
    if after > 0 {
        let mut tail = base;
        set_count(&mut tail, after);
        replacement.push(tail);
    }
    items.splice(index..=index, replacement);
    &mut items[index + target_offset]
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

    pub(crate) fn parse_value_for_run(value: Value, run: &Path) -> Result<Self, String> {
        let raw: RawConfig = serde_json::from_value(value).map_err(|error| error.to_string())?;
        let config = Self::from_raw(raw, run)?;
        config.check()?;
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
        let defaults = TopModelDefaults {
            top_provider,
            raw_provider: raw.provider,
            top_account: &top_account,
            top_api_base: &api_base,
            top_max_output_tokens: max_output_tokens,
            top_reasoning_effort: &reasoning_effort,
            top_prices: raw.prices.as_ref(),
        };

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
                    role: None,
                    baton: None,
                    leg_dollars: None,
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
                    if let Some(role) = &spec.role {
                        validate_role_name(role).map_err(|error| format!("{label}: {error}"))?;
                    }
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
                    let resolved = defaults.resolve_fields(
                        &label,
                        spec_provider,
                        spec.account,
                        spec.api_base,
                        spec.max_output_tokens,
                        spec.reasoning_effort,
                    )?;
                    let spec_context_window_tokens = context_window_tokens_override
                        .unwrap_or_else(|| default_context_window_tokens(spec_provider));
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
                        role: spec.role,
                        baton: spec.baton,
                        leg_dollars: spec.leg_dollars,
                        brief,
                        provider: spec_provider,
                        configured_provider,
                        model,
                        reasoning_effort: resolved.reasoning_effort,
                        api_base: resolved.api_base,
                        account: resolved.account,
                        auth_file: resolved.auth_file,
                        max_output_tokens: resolved.max_output_tokens,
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

        let judge_model = raw
            .judge_model
            .map(|spec| resolve_model_spec(spec, "judge_model", &defaults))
            .transpose()?;
        let referee_model = raw
            .referee_model
            .map(|spec| resolve_model_spec(spec, "referee_model", &defaults))
            .transpose()?;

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
            judge_model,
            judge_budget_dollars: raw.judge_budget_dollars,
            referee_model,
            leg_dollars: raw.leg_dollars,
            stall_dollars: raw.stall_dollars,
            baton: raw.baton,
            referee: raw.referee,
            sandbox,
            allow_host_network: raw.allow_host_network,
            max_submission_bytes,
            max_submission_files,
            prices: raw.prices,
            agent_memory_bytes: raw.agent_memory_bytes,
            agent_cpus: raw.agent_cpus,
            bash_timeout_seconds,
            context_window_tokens_override,
        })
    }

    pub fn package_raw(&self) -> &Path {
        &self.raw.package
    }

    pub fn effective_referee<'a>(&'a self, package: &'a Package) -> &'a RefereeSpec {
        self.referee.as_ref().unwrap_or(&package.manifest.referee)
    }

    pub(super) fn resolve_slot_role_and_baton<'a>(
        &'a self,
        slot: &'a AgentSlot,
        package: &'a Package,
        agent: u32,
    ) -> Result<(&'a str, BatonMode, Option<f64>), String> {
        assert!(
            !package.manifest.roles.is_empty(),
            "validated package manifest declares at least one role"
        );
        let (role_name, manifest_baton) = match slot.role.as_deref() {
            Some(requested) => {
                let Some((declared, manifest_baton)) = package
                    .manifest
                    .roles
                    .iter()
                    .find(|(declared, _)| declared == requested)
                else {
                    let declared: Vec<&str> = package
                        .manifest
                        .roles
                        .iter()
                        .map(|(name, _)| name.as_str())
                        .collect();
                    return Err(format!(
                        "agent {agent} requests unknown role {requested:?}; package declares roles: {}",
                        declared.join(", ")
                    ));
                };
                (declared.as_str(), *manifest_baton)
            }
            None => {
                let index = ((agent - 1) as usize) % package.manifest.roles.len();
                let (declared, baton) = &package.manifest.roles[index];
                (declared.as_str(), *baton)
            }
        };
        let baton = slot.baton.or(self.baton).unwrap_or(manifest_baton);
        if baton == BatonMode::Seed
            && matches!(package.manifest.objective, Objective::Catalog { .. })
        {
            return Err(format!(
                "agent {agent} (role {role_name:?}) resolves to baton mode \"seed\" on a catalog objective; use \"blind\" or \"observe\""
            ));
        }
        let leg_dollars = slot.leg_dollars.or(self.leg_dollars);
        Ok((role_name, baton, leg_dollars))
    }

    pub fn resolved_slot_role_and_baton<'a>(
        &'a self,
        package: &'a Package,
        agent: u32,
    ) -> Result<(&'a str, BatonMode, Option<f64>), String> {
        self.resolve_slot_role_and_baton(self.slot(agent), package, agent)
    }

    pub fn slot(&self, agent: u32) -> &AgentSlot {
        assert!(
            agent >= 1 && agent <= self.agents,
            "agent {agent} is out of range 1..={}",
            self.agents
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
        let group = split_rle_slot(
            &mut self.groups,
            agent,
            self.agents,
            |group| group.count,
            |group, count| group.count = count,
        );
        &mut group.slot
    }

    pub(crate) fn set_extended_limits(
        &mut self,
        budget_dollars: Option<f64>,
        judge_budget_dollars: Option<f64>,
        leg_dollars: Option<f64>,
        stall_dollars: Option<f64>,
    ) {
        if let Some(budget) = budget_dollars {
            self.budget_dollars = budget;
            self.raw.budget_dollars = budget;
        }
        if let Some(judge_budget) = judge_budget_dollars {
            self.judge_budget_dollars = Some(judge_budget);
            self.raw.judge_budget_dollars = Some(judge_budget);
        }
        if let Some(leg) = leg_dollars {
            self.leg_dollars = Some(leg);
            self.raw.leg_dollars = Some(leg);
        }
        if let Some(stall) = stall_dollars {
            self.stall_dollars = Some(stall);
            self.raw.stall_dollars = Some(stall);
        }
    }

    pub(crate) fn update_raw_slot(&mut self, agent: u32, f: impl FnOnce(&mut RawAgentSpec)) {
        if let RawAgents::Count(total) = self.raw.agents {
            self.raw.agents = RawAgents::Specs(vec![RawAgentSpec {
                count: (total > 1).then_some(total),
                ..RawAgentSpec::default()
            }]);
        }
        let RawAgents::Specs(specs) = &mut self.raw.agents else {
            unreachable!("Count normalized above");
        };
        let target = split_rle_slot(
            specs,
            agent,
            self.agents,
            |spec| spec.count.unwrap_or(1),
            |spec, count| spec.count = (count > 1).then_some(count),
        );
        f(target);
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
        if !self.raw_agents_was_list
            && merged.len() == 1
            && merged[0].same_fields(&RawAgentSpec::default())
        {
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
        let accounts = accounts_root().ok().map(|dir| {
            let canonical = dir.canonicalize().unwrap_or_else(|_| dir.clone());
            (dir, canonical)
        });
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
                let overlap_err = |accounts_dir: &Path| {
                    format!(
                        "brief {} of {label} overlaps the protected accounts directory {}; place briefs outside credential directories",
                        brief.display(),
                        accounts_dir.display()
                    )
                };
                if let Some((accounts_dir, _)) = &accounts
                    && paths_overlap(brief, accounts_dir)
                {
                    return Err(overlap_err(accounts_dir));
                }
                let bytes = read_regular_nofollow(brief, CONFIG_READ_BYTES_MAX)
                    .map_err(|error| format!("{error}; give {label} a readable UTF-8 brief"))?;
                if let Some((accounts_dir, accounts_canonical)) = &accounts {
                    let canonical = brief.canonicalize().map_err(|error| {
                        format!(
                            "cannot resolve brief {} of {label}: {error}",
                            brief.display()
                        )
                    })?;
                    if paths_overlap(&canonical, accounts_dir)
                        || paths_overlap(&canonical, accounts_canonical)
                    {
                        return Err(overlap_err(accounts_dir));
                    }
                }
                let text = String::from_utf8(bytes).map_err(|_| {
                    format!(
                        "{} is not UTF-8 text; give {label} a readable UTF-8 brief",
                        brief.display()
                    )
                })?;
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
            account: &slot.account,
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

    pub fn context_window_for_agent(&self, agent: u32) -> u64 {
        self.slot(agent).context_window_tokens
    }

    pub fn agent_config(
        &self,
        native: &NativeRunner<'_>,
        proxy_socket: Option<&Path>,
    ) -> agent::SessionConfig {
        let credentials = match proxy_socket {
            Some(socket) => agent::Credentials::ProxySocket(socket.to_path_buf()),
            None => agent::Credentials::AuthFile(native.auth_file.to_path_buf()),
        };
        agent::SessionConfig {
            configured_provider: native.configured_provider,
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
