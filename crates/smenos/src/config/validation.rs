use super::{
    CONFIG_FILE_NAME, Config, JUDGE_PROXY_NAME_MAX_LEN, Judge, Objective, PROXY_SOCKET_PREFIX,
    Prices, Provider, RawJudge, RawObjective, SECONDS_PER_MINUTE, SandboxMode, StageLimits,
    is_valid_judge_proxy_name, judge_proxy_env_suffix,
};
use crate::auth::{home_dir, validate_account_name};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

fn absolute(path: &Path, key: &str) -> Result<(), String> {
    if path.is_absolute() {
        return Ok(());
    }
    Err(format!(
        "{key} is {}, which is not absolute; give a full path",
        path.display()
    ))
}

pub fn clean_absolute_path(path: &Path, key: &str) -> Result<(), String> {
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
    clean_absolute_path(&normalized, key)?;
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

pub(super) fn validate_judge_proxy_name(name: &str) -> Result<(), String> {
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
    if let Some(cache_write) = prices.cache_write
        && (!cache_write.is_finite() || cache_write < 0.0)
    {
        let key = match label {
            Some(name) => format!("prices.cache_write of {name}"),
            None => "prices.cache_write".to_owned(),
        };
        return Err(format!(
            "{key} is {cache_write}; give dollars per million tokens, zero or more"
        ));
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

impl StageLimits {
    fn validate_substage(&self, stage: &str, action: &str) -> Result<(), String> {
        if self.command.trim().is_empty() {
            return Err(format!(
                "{stage}.command is empty; give the shell command that {action}"
            ));
        }
        if self.time_limit_seconds == 0 || self.memory_bytes == 0 {
            return Err(format!(
                "{stage} has a zero time_limit_seconds or memory_bytes; give both above zero"
            ));
        }
        if !duration_fits_instant(Duration::from_secs(self.time_limit_seconds)) {
            return Err(format!(
                "{stage}.time_limit_seconds is {}, which is too large to time; give fewer",
                self.time_limit_seconds
            ));
        }
        Ok(())
    }

    fn validate_primary(&self, judge_path: &Path) -> Result<(), String> {
        if self.command.trim().is_empty() {
            return Err(format!(
                "{} has an empty command; give the shell command that judges a submission",
                judge_path.display()
            ));
        }
        if self.time_limit_seconds == 0 || self.memory_bytes == 0 {
            return Err(format!(
                "{} has a zero time_limit_seconds or memory_bytes; give both above zero",
                judge_path.display()
            ));
        }
        if !duration_fits_instant(Duration::from_secs(self.time_limit_seconds)) {
            return Err(format!(
                "{}: time_limit_seconds is {}, which is too large to time; give fewer",
                judge_path.display(),
                self.time_limit_seconds
            ));
        }
        Ok(())
    }
}

impl Config {
    pub(super) fn check(&self) -> Result<(), String> {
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
        if self.max_submission_bytes == 0 {
            return Err("max_submission_bytes is 0; must be at least 1".to_owned());
        }
        if self.max_submission_files == 0 {
            return Err("max_submission_files is 0; must be at least 1".to_owned());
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
            prices_check(&slot.prices_raw, Some(&label))?;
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
}

impl RawJudge {
    pub(super) fn into_judge(self, judge_path: &Path) -> Result<Judge, String> {
        let prefix_err = |error: String| format!("{}: {error}", judge_path.display());
        let objective = match self.objective {
            RawObjective::SingleDirection {
                direction,
                min_delta,
            } => {
                if let Some(delta) = min_delta
                    && (!delta.is_finite() || delta < 0.0)
                {
                    return Err(prefix_err(format!(
                        "objective.min_delta is {delta}; give a finite number zero or more"
                    )));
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
                    return Err(prefix_err(
                        "objective.metrics is empty; give at least one metric".to_owned(),
                    ));
                }
                for name in metrics.keys() {
                    if name.is_empty() {
                        return Err(prefix_err(
                            "a metric has an empty name; give a non-empty name".to_owned(),
                        ));
                    }
                    if name == "-" {
                        return Err(prefix_err(
                            "metric name \"-\" is reserved; give another name".to_owned(),
                        ));
                    }
                    if name.chars().any(|character| {
                        character.is_whitespace()
                            || character.is_control()
                            || character == '='
                            || character == ','
                    }) {
                        return Err(prefix_err(format!(
                            "metric name {name:?} contains whitespace, control characters, '=' or ','; give a name without them"
                        )));
                    }
                }
                for (name, &value) in &epsilon {
                    if !metrics.contains_key(name) {
                        return Err(prefix_err(format!(
                            "objective.epsilon names unknown metric {name:?}; every epsilon key must appear in objective.metrics"
                        )));
                    }
                    if !value.is_finite() || value < 0.0 {
                        return Err(prefix_err(format!(
                            "objective.epsilon.{name} is {value}; give a finite number zero or more"
                        )));
                    }
                }
                if max_entries == Some(0) {
                    return Err(prefix_err(
                        "objective.max_entries is 0; give an integer of at least 1 or omit max_entries"
                            .to_owned(),
                    ));
                }
                Objective::ParetoFrontier {
                    metrics,
                    epsilon,
                    max_entries,
                }
            }
            RawObjective::Catalog {} => Objective::Catalog,
        };
        if let Some(preflight) = &self.preflight {
            preflight
                .validate_substage("preflight", "preflights a submission")
                .map_err(prefix_err)?;
        }
        if let Some(recheck) = &self.recheck {
            recheck
                .validate_substage("recheck", "rechecks a submission before commit")
                .map_err(prefix_err)?;
        }
        if self.mount_results && self.sandbox != SandboxMode::Bwrap {
            return Err(prefix_err(
                "mount_results: true requires judge sandbox \"bwrap\"; set sandbox to \"bwrap\" or omit mount_results"
                    .to_owned(),
            ));
        }
        let limits = StageLimits {
            command: self.command,
            time_limit_seconds: self.time_limit_seconds,
            memory_bytes: self.memory_bytes,
        };
        limits.validate_primary(judge_path)?;
        Ok(Judge {
            limits,
            sandbox: self.sandbox,
            mount_results: self.mount_results,
            preflight: self.preflight,
            recheck: self.recheck,
            objective,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{DEFAULT_MAX_SUBMISSION_BYTES, DEFAULT_MAX_SUBMISSION_FILES, RawConfig};
    use super::*;
    use serde_json::{Value, json};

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
        assert_eq!(config.to_json_value()["agents"], json!(u32::MAX));

        config.slot_mut(2).model = "special-mid".to_owned();
        config.update_raw_slot(2, |spec| spec.model = Some("special-mid".to_owned()));
        assert_eq!(config.groups.len(), 3);
        assert_eq!(config.groups[0].count, 1);
        assert_eq!(config.groups[1].count, 1);
        assert_eq!(config.groups[2].count, u32::MAX - 2);
        assert_eq!(config.slot(1).model, "model-under-test");
        assert_eq!(config.slot(2).model, "special-mid");
        assert_eq!(config.slot(3).model, "model-under-test");
        assert_eq!(config.slot(u32::MAX).model, "model-under-test");

        config.slot_mut(u32::MAX).model = "special-last".to_owned();
        config.update_raw_slot(u32::MAX, |spec| {
            spec.model = Some("special-last".to_owned())
        });
        assert_eq!(config.groups.len(), 4);
        assert_eq!(config.slot(u32::MAX - 1).model, "model-under-test");
        assert_eq!(config.slot(u32::MAX).model, "special-last");

        let rendered = config.to_json_value();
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
        config.update_raw_slot(2, |spec| spec.model = None);
        config.slot_mut(u32::MAX).model = "model-under-test".to_owned();
        config.update_raw_slot(u32::MAX, |spec| spec.model = None);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.to_json_value()["agents"], json!(u32::MAX));
    }

    #[test]
    fn explicit_slot_overrides_matching_top_defaults_are_preserved() {
        let run = Path::new("/var/tmp/smenos-raw-preserve");
        let cfg = parse_config(
            json!({
                "package": "../pkg",
                "model": "gpt-5",
                "reasoning_effort": "high",
                "minutes": 10.0,
                "budget_dollars": 5.0,
                "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 },
                "agents": [
                    { "name": "scout", "model": "gpt-5", "reasoning_effort": "high" },
                    {}
                ]
            }),
            run,
        )
        .expect("parse explicit matching overrides");
        let rendered = cfg.to_json_value();
        assert_eq!(rendered["reasoning_effort"], json!("high"));
        assert_eq!(
            rendered["agents"][0],
            json!({ "name": "scout", "model": "gpt-5", "reasoning_effort": "high" })
        );
        assert_eq!(cfg.agent_names(), vec![Some("scout".to_owned()), None]);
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
            config.to_json_value()["agents"],
            json!([{ "name": "scout", "count": u32::MAX }])
        );
    }

    #[test]
    fn submission_caps_and_cache_write_defaults_validate_and_round_trip() {
        let run = Path::new("/var/tmp/smenos-caps-unit");
        let ant = parse_config(
            json!({
                "package": "/var/tmp/smenos-rle-pkg",
                "agents": 2,
                "provider": "anthropic",
                "model": "claude-opus-4-6",
                "minutes": 5.0,
                "budget_dollars": 1.0,
                "prices": { "input": 4.0, "cached_input": 0.4, "output": 20.0 }
            }),
            run,
        )
        .expect("parse anthropic config");
        assert_eq!(ant.max_submission_bytes, DEFAULT_MAX_SUBMISSION_BYTES);
        assert_eq!(ant.max_submission_files, DEFAULT_MAX_SUBMISSION_FILES);
        assert_eq!(ant.prices_for_agent(1).cache_write, Some(5.0));
        let rendered = ant.to_json_value();
        assert!(rendered.get("max_submission_bytes").is_none());
        assert!(rendered.get("max_submission_files").is_none());
        assert!(rendered["prices"].get("cache_write").is_none());
        assert_eq!(rendered["agents"], json!(2));

        let bad_bytes = parse_config(
            json!({
                "package": "/var/tmp/smenos-rle-pkg",
                "agents": 1,
                "model": "gpt-5",
                "minutes": 5.0,
                "budget_dollars": 1.0,
                "max_submission_bytes": 0,
                "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
            }),
            run,
        )
        .err()
        .expect("reject zero max_submission_bytes");
        assert!(bad_bytes.contains("max_submission_bytes"), "{bad_bytes}");

        let bad_files = parse_config(
            json!({
                "package": "/var/tmp/smenos-rle-pkg",
                "agents": 1,
                "model": "gpt-5",
                "minutes": 5.0,
                "budget_dollars": 1.0,
                "max_submission_files": 0,
                "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
            }),
            run,
        )
        .err()
        .expect("reject zero max_submission_files");
        assert!(bad_files.contains("max_submission_files"), "{bad_files}");
    }
}
