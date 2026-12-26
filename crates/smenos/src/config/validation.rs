use super::{
    BatonMode, CONFIG_FILE_NAME, Config, ModelSpec, Objective, Package, Prices, Provider,
    RefereeSpec, SECONDS_PER_MINUTE, SandboxMode,
};
use crate::auth::{home_dir, validate_account_name};
use crate::fs_safe::read_regular_capped;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const MONEY_EPSILON: f64 = 1e-9;
const MIN_CPUS: f64 = 0.01;
const PROC_MEMINFO_READ_MAX: u64 = 65_536;

fn money_tolerance(left: f64, right: f64) -> f64 {
    MONEY_EPSILON.max(left.abs().max(right.abs()) * (16.0 * f64::EPSILON))
}

fn host_physical_memory_bytes() -> Option<u64> {
    let bytes = read_regular_capped(Path::new("/proc/meminfo"), PROC_MEMINFO_READ_MAX).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let mut parts = rest.split_whitespace();
            let value = parts.next()?.parse::<u64>().ok()?;
            let unit = parts.next().unwrap_or("kB");
            return match unit {
                "kB" | "KB" => value.checked_mul(1024),
                "B" => Some(value),
                _ => None,
            };
        }
    }
    None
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

pub fn validate_role_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("role name is empty; give a non-empty role name".to_owned());
    }
    if name == "-" || name == "." || name == ".." {
        return Err(format!(
            "role name {name:?} is reserved; give another role name"
        ));
    }
    if name
        .chars()
        .any(|character| character.is_whitespace() || character.is_control() || character == '/')
    {
        return Err(format!(
            "role name {name:?} contains whitespace, control characters or '/'; give a single token"
        ));
    }
    Ok(())
}

pub fn validate_metric_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("a metric has an empty name; give a non-empty name".to_owned());
    }
    if name == "-" {
        return Err("metric name \"-\" is reserved; give another name".to_owned());
    }
    if name.chars().any(|character| {
        character.is_whitespace() || character.is_control() || character == '=' || character == ','
    }) {
        return Err(format!(
            "metric name {name:?} contains whitespace, control characters, '=' or ','; give a name without them"
        ));
    }
    Ok(())
}

fn check_model_spec(spec: &ModelSpec, field_name: &str) -> Result<(), String> {
    non_empty(
        &spec.model,
        &format!("{field_name}.model"),
        "give a non-empty model name",
    )?;
    non_empty(
        &spec.reasoning_effort,
        &format!("{field_name}.reasoning_effort"),
        "give a non-empty reasoning effort",
    )?;
    non_empty(
        &spec.api_base,
        &format!("{field_name}.api_base"),
        "give a non-empty API base URL",
    )?;
    crate::proxy::validate_base_url(&spec.api_base)
        .map_err(|error| format!("{field_name}.api_base is not a valid URL: {error}"))?;
    validate_account_name(&spec.account).map_err(|error| format!("{field_name}: {error}"))?;
    if spec.max_output_tokens == Some(0) {
        return Err(format!(
            "{field_name}.max_output_tokens is 0; give tokens above zero or omit it"
        ));
    }
    if spec.provider == Provider::Anthropic && spec.max_output_tokens.is_none() {
        return Err(format!(
            "{field_name} uses provider \"anthropic\" without max_output_tokens; give a positive integer"
        ));
    }
    if let Some(seconds) = spec.timeout_seconds {
        if seconds == 0 {
            return Err(format!(
                "{field_name}.timeout_seconds is 0; give seconds above zero or omit it"
            ));
        }
        if !duration_fits_instant(Duration::from_secs(seconds)) {
            return Err(format!(
                "{field_name}.timeout_seconds is {seconds}, which is too large to time; give fewer"
            ));
        }
    }
    prices_check(&spec.prices_raw, Some(field_name))?;
    prices_check(&spec.prices, Some(field_name))?;
    Ok(())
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
        if self.max_submission_bytes == 0 {
            return Err("max_submission_bytes is 0; must be at least 1".to_owned());
        }
        if self.max_submission_files == 0 {
            return Err("max_submission_files is 0; must be at least 1".to_owned());
        }
        if self.agent_memory_bytes == Some(0) {
            return Err("agent_memory_bytes is 0; give bytes above zero".to_owned());
        }
        if let Some(cpus) = self.agent_cpus
            && (!cpus.is_finite() || cpus < MIN_CPUS || (cpus * 100.0).round() < 1.0)
        {
            return Err(format!(
                "agent_cpus is {cpus}; give a finite number of at least 0.01"
            ));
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
        if let Some(leg) = self.leg_dollars {
            amount(leg, "leg_dollars")?;
        }
        if let Some(stall) = self.stall_dollars {
            amount(stall, "stall_dollars")?;
        }
        if let Some(judge_budget) = self.judge_budget_dollars {
            amount(judge_budget, "judge_budget_dollars")?;
        }
        match (&self.judge_model, self.judge_budget_dollars) {
            (Some(_), None) => {
                return Err(
                    "judge_model is set without judge_budget_dollars; set both or omit both"
                        .to_owned(),
                );
            }
            (None, Some(_)) => {
                return Err(
                    "judge_budget_dollars is set without judge_model; set both or omit both"
                        .to_owned(),
                );
            }
            (Some(spec), Some(_)) => check_model_spec(spec, "judge_model")?,
            (None, None) => {}
        }
        if let Some(spec) = &self.referee_model {
            check_model_spec(spec, "referee_model")?;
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
            if let Some(role) = &slot.role {
                validate_role_name(role).map_err(|error| format!("{label}: {error}"))?;
            }
            if let Some(leg) = slot.leg_dollars {
                amount(leg, &format!("leg_dollars of {label}"))?;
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
        Ok(())
    }

    pub fn validate_against_package(&self, package: &Package) -> Result<Vec<String>, String> {
        let mut warnings = Vec::new();
        let num_roles = package.manifest.roles.len();
        assert!(
            num_roles >= 1,
            "validated package manifest declares at least one role"
        );
        if self.judge_model.is_some() != self.judge_budget_dollars.is_some() {
            return Err(
                "judge_model and judge_budget_dollars must be set together or omitted together"
                    .to_owned(),
            );
        }
        let is_catalog = matches!(package.manifest.objective, Objective::Catalog { .. });
        let per_agent_budget = self.budget_dollars / (self.agents as f64);
        let mut max_leg_dollars: Option<f64> = None;
        let mut warned_tight_leg = false;
        let mut first_agent: u32 = 1;

        for group in &self.groups {
            let slot = &group.slot;
            match slot.role.as_deref() {
                Some(requested) => {
                    let Some((_, manifest_baton)) = package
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
                            "agent {first_agent} requests unknown role {requested:?}; package declares roles: {}",
                            declared.join(", ")
                        ));
                    };
                    let resolved_baton = slot.baton.or(self.baton).unwrap_or(*manifest_baton);
                    if is_catalog && resolved_baton == BatonMode::Seed {
                        return Err(format!(
                            "agent {first_agent} (role {requested:?}) resolves to baton mode \"seed\" on a catalog objective; use \"blind\" or \"observe\""
                        ));
                    }
                }
                None => {
                    let start_offset = ((first_agent - 1) as usize) % num_roles;
                    let span = (group.count as usize).min(num_roles);
                    for step in 0..span {
                        let (role_name, manifest_baton) =
                            &package.manifest.roles[(start_offset + step) % num_roles];
                        let resolved_baton = slot.baton.or(self.baton).unwrap_or(*manifest_baton);
                        if is_catalog && resolved_baton == BatonMode::Seed {
                            let offending_agent = first_agent.saturating_add(step as u32);
                            return Err(format!(
                                "agent {offending_agent} (role {role_name:?}) resolves to baton mode \"seed\" on a catalog objective; use \"blind\" or \"observe\""
                            ));
                        }
                    }
                }
            }

            if let Some(leg) = slot.leg_dollars.or(self.leg_dollars) {
                amount(leg, "leg_dollars")?;
                if per_agent_budget + money_tolerance(per_agent_budget, leg) < leg {
                    return Err(format!(
                        "budget_dollars ({:.4}) across {} agent(s) gives {:.4} per agent, below leg_dollars ({:.4}); raise budget_dollars, lower leg_dollars, or reduce agents",
                        self.budget_dollars, self.agents, per_agent_budget, leg
                    ));
                }
                let warn_threshold = 1.5 * leg;
                if per_agent_budget + money_tolerance(per_agent_budget, warn_threshold)
                    < warn_threshold
                    && !warned_tight_leg
                {
                    warnings.push(format!(
                        "per-agent budget ({:.2}) is less than 1.5x leg_dollars ({:.2}); agents may complete only a single leg before budget_dollars is exhausted",
                        per_agent_budget, leg
                    ));
                    warned_tight_leg = true;
                }
                max_leg_dollars = Some(max_leg_dollars.map_or(leg, |prev| prev.max(leg)));
            }

            if let Some(min_ctx) = package
                .manifest
                .requires
                .as_ref()
                .and_then(|req| req.context_tokens)
                && slot.context_window_tokens < min_ctx
            {
                return Err(format!(
                    "agent {first_agent} context_window_tokens ({}) is below package requires.context_tokens ({min_ctx})",
                    slot.context_window_tokens
                ));
            }

            first_agent = first_agent.saturating_add(group.count);
        }

        if let Some(stall) = self.stall_dollars {
            amount(stall, "stall_dollars")?;
            if let Some(leg) = max_leg_dollars {
                let min_stall = (self.agents as f64) * leg;
                if stall + money_tolerance(stall, min_stall) < min_stall {
                    return Err(format!(
                        "stall_dollars ({:.4}) is below agents * leg_dollars ({} * {:.4} = {:.4}); raise stall_dollars to at least {:.4}",
                        stall, self.agents, leg, min_stall, min_stall
                    ));
                }
            } else {
                let min_reasonable = (0.05 * self.budget_dollars).min(self.agents as f64);
                if stall < min_reasonable {
                    warnings.push(format!(
                        "stall_dollars ({stall:.2}) is set without leg_dollars and is very small relative to budget_dollars (${:.2}) across {} agent(s); the run may terminate prematurely as stalled",
                        self.budget_dollars, self.agents
                    ));
                }
            }
        }

        if package.manifest.roles.len() > 1 {
            let mut assigned_roles = std::collections::BTreeSet::new();
            for agent in 1..=self.agents {
                if let Ok((role_name, _, _)) = self.resolved_slot_role_and_baton(package, agent) {
                    assigned_roles.insert(role_name.to_owned());
                }
            }
            for (declared_role, _) in &package.manifest.roles {
                if !assigned_roles.contains(declared_role.as_str()) {
                    warnings.push(format!(
                        "role {declared_role:?} declared in manifest.json has 0 assigned agent slots in config.json"
                    ));
                }
            }
        }

        let min_cpus = package.manifest.requires.as_ref().and_then(|req| req.cpus);
        if let (Some(configured_cpus), Some(req_cpus)) = (self.agent_cpus, min_cpus)
            && configured_cpus < req_cpus
        {
            return Err(format!(
                "agent_cpus ({configured_cpus}) is below package requires.cpus ({req_cpus}); raise agent_cpus to at least {req_cpus}"
            ));
        }

        if let Some(host_nproc) = std::thread::available_parallelism().ok().map(usize::from) {
            let host_cpus = host_nproc as f64;
            match self.agent_cpus {
                Some(configured_cpus) => {
                    let requested_total = (self.agents as f64) * configured_cpus;
                    if requested_total > host_cpus + 1e-9 {
                        return Err(format!(
                            "agents ({}) * agent_cpus ({configured_cpus}) = {requested_total} exceeds host CPU count ({host_nproc}); reduce agents or lower agent_cpus",
                            self.agents
                        ));
                    }
                }
                None => {
                    let effective_cpus = min_cpus.unwrap_or(1.0);
                    let implied_total = (self.agents as f64) * effective_cpus;
                    if implied_total > host_cpus + 1e-9 {
                        warnings.push(format!(
                            "agents ({}) * {effective_cpus} CPU(s) = {implied_total} exceeds host CPU count ({host_nproc}) without agent_cpus configured",
                            self.agents
                        ));
                    }
                }
            }
        }

        let min_mem = package
            .manifest
            .requires
            .as_ref()
            .and_then(|req| req.memory_bytes);
        if let (Some(configured_mem), Some(req_mem)) = (self.agent_memory_bytes, min_mem)
            && configured_mem < req_mem
        {
            return Err(format!(
                "agent_memory_bytes ({configured_mem}) is below package requires.memory_bytes ({req_mem}); raise agent_memory_bytes to at least {req_mem}"
            ));
        }
        if let Some(host_mem) = host_physical_memory_bytes() {
            if let Some(req_mem) = min_mem
                && req_mem > host_mem
            {
                warnings.push(format!(
                    "package requires.memory_bytes ({req_mem}) exceeds host physical memory ({host_mem} bytes)"
                ));
            } else if let Some(per_agent_mem) = self.agent_memory_bytes.or(min_mem) {
                let total_mem = per_agent_mem.saturating_mul(u64::from(self.agents));
                if total_mem > host_mem {
                    let source = if self.agent_memory_bytes.is_some() {
                        "agent_memory_bytes"
                    } else {
                        "package requires.memory_bytes"
                    };
                    warnings.push(format!(
                        "agents ({}) * {source} ({per_agent_mem}) = {total_mem} exceeds host physical memory ({host_mem} bytes)",
                        self.agents
                    ));
                }
            }
        }
        if self.sandbox == SandboxMode::None {
            warnings.push(
                "sandbox is \"none\"; worker agents run without namespace isolation".to_owned(),
            );
        }
        if package.manifest.judge.sandbox == SandboxMode::None {
            warnings.push(
                "judge.sandbox is \"none\"; judge commands run without namespace isolation"
                    .to_owned(),
            );
        }
        if matches!(
            self.effective_referee(package),
            RefereeSpec::Command {
                sandbox: SandboxMode::None,
                ..
            }
        ) || matches!(
            package.manifest.referee,
            RefereeSpec::Command {
                sandbox: SandboxMode::None,
                ..
            }
        ) && self.referee.is_none()
        {
            warnings.push(
                "referee.sandbox is \"none\"; custom referee commands run without namespace isolation"
                    .to_owned(),
            );
        }

        Ok(warnings)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        DEFAULT_MAX_SUBMISSION_BYTES, DEFAULT_MAX_SUBMISSION_FILES, Direction, Manifest,
        MetricSpec, Package, RawConfig, RefereeSpec,
    };
    use super::*;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    fn must<T, E: std::fmt::Display>(result: Result<T, E>, context: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{context}: {error}"),
        }
    }

    fn parse_config(value: Value, run: &Path) -> Result<Config, String> {
        let raw: RawConfig = serde_json::from_value(value).map_err(|error| error.to_string())?;
        let config = Config::from_raw(raw, run)?;
        config.check()?;
        Ok(config)
    }

    fn dummy_package(manifest_json: &str) -> Package {
        let manifest: Manifest = must(serde_json::from_str(manifest_json), "parse manifest");
        Package {
            directory: PathBuf::from("/var/tmp/smenos-dummy-pkg"),
            manifest,
            brief: "Solve the task.\n".to_owned(),
            role_briefs: BTreeMap::new(),
            public_dir: None,
            workspace_dir: None,
            baseline: None,
        }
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
        let mut config = must(parse_config(base, run), "parse u32::MAX agents count");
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
        let cfg = must(
            parse_config(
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
            ),
            "parse explicit matching overrides",
        );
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
        let Some(error) = parse_config(overflow, run).err() else {
            panic!("expected overflow error");
        };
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
        let config = must(parse_config(max_spec, run), "parse u32::MAX spec");
        assert_eq!(config.agents, u32::MAX);
        assert_eq!(config.groups.len(), 1);
        assert_eq!(config.slot_name(1), Some("scout"));
        assert_eq!(config.slot_name(u32::MAX), Some("scout"));
        assert!(must(config.briefs_read(), "read empty briefs").is_empty());
        assert_eq!(
            config.to_json_value()["agents"],
            json!([{ "name": "scout", "count": u32::MAX }])
        );
    }

    #[test]
    fn manifest_preserves_role_declaration_order_and_validates_against_package() {
        let pkg = dummy_package(
            r#"{
                "roles": {
                    "zebra": "blind",
                    "alpha": "observe",
                    "middle": "blind"
                },
                "objective": {
                    "kind": "catalog",
                    "rank": { "direction": "higher", "min_delta": 2.0 }
                },
                "judge": {
                    "command": "python3 judge/check.py",
                    "concurrency": 2,
                    "time_limit_seconds": 30,
                    "memory_bytes": 536870912
                },
                "referee": { "kind": "plateau", "check_every_turns": 15 }
            }"#,
        );
        assert_eq!(
            pkg.manifest.roles,
            vec![
                ("zebra".to_owned(), BatonMode::Blind),
                ("alpha".to_owned(), BatonMode::Observe),
                ("middle".to_owned(), BatonMode::Blind),
            ]
        );
        assert_eq!(
            pkg.manifest.objective,
            Objective::Catalog {
                rank: Some(MetricSpec {
                    direction: Direction::Higher,
                    min_delta: Some(2.0),
                })
            }
        );
        assert_eq!(
            pkg.manifest.referee,
            RefereeSpec::Plateau {
                check_every_turns: 15
            }
        );

        let run = Path::new("/var/tmp/smenos-manifest-order");
        let cfg = must(
            parse_config(
                json!({
                    "package": "/var/tmp/smenos-dummy-pkg",
                    "agents": 4,
                    "model": "gpt-5",
                    "judge_model": "gpt-5-mini",
                    "judge_budget_dollars": 5.0,
                    "leg_dollars": 2.0,
                    "stall_dollars": 8.0,
                    "minutes": 10.0,
                    "budget_dollars": 20.0,
                    "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
                }),
                run,
            ),
            "parse config",
        );
        let warnings = must(
            cfg.validate_against_package(&pkg),
            "validate_against_package",
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            cfg.resolved_slot_role_and_baton(&pkg, 1),
            Ok(("zebra", BatonMode::Blind, Some(2.0)))
        );
        assert_eq!(
            cfg.resolved_slot_role_and_baton(&pkg, 2),
            Ok(("alpha", BatonMode::Observe, Some(2.0)))
        );
        assert_eq!(
            cfg.resolved_slot_role_and_baton(&pkg, 3),
            Ok(("middle", BatonMode::Blind, Some(2.0)))
        );
        assert_eq!(
            cfg.resolved_slot_role_and_baton(&pkg, 4),
            Ok(("zebra", BatonMode::Blind, Some(2.0)))
        );
        let rendered = cfg.to_json_value();
        assert_eq!(rendered["judge_model"], json!("gpt-5-mini"));
        assert_eq!(rendered["judge_budget_dollars"], json!(5.0));
    }

    #[test]
    fn submission_caps_and_cache_write_defaults_validate_and_round_trip() {
        let run = Path::new("/var/tmp/smenos-caps-unit");
        let ant = must(
            parse_config(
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
            ),
            "parse anthropic config",
        );
        assert_eq!(ant.max_submission_bytes, DEFAULT_MAX_SUBMISSION_BYTES);
        assert_eq!(ant.max_submission_files, DEFAULT_MAX_SUBMISSION_FILES);
        assert_eq!(ant.prices_for_agent(1).cache_write, Some(5.0));
        let rendered = ant.to_json_value();
        assert!(rendered.get("max_submission_bytes").is_none());
        assert!(rendered.get("max_submission_files").is_none());
        assert!(rendered["prices"].get("cache_write").is_none());
        assert_eq!(rendered["agents"], json!(2));

        let Some(bad_bytes) = parse_config(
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
        .err() else {
            panic!("expected zero max_submission_bytes error");
        };
        assert!(bad_bytes.contains("max_submission_bytes"), "{bad_bytes}");

        let Some(bad_files) = parse_config(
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
        .err() else {
            panic!("expected zero max_submission_files error");
        };
        assert!(bad_files.contains("max_submission_files"), "{bad_files}");
    }

    #[test]
    fn duplicate_pareto_keys_cpus_lower_bound_concurrency_cap_and_money_epsilon_validate() {
        let dup_manifest = r#"{
            "objective": {
                "kind": "pareto-frontier",
                "metrics": { "acc": "higher", "acc": "lower" }
            },
            "judge": { "command": "true", "time_limit_seconds": 10, "memory_bytes": 1024 }
        }"#;
        let Some(dup_err) = serde_json::from_str::<Manifest>(dup_manifest).err() else {
            panic!("expected duplicate metric key error");
        };
        assert!(
            dup_err.to_string().contains("duplicate metric key"),
            "{dup_err}"
        );

        let low_cpu_manifest = r#"{
            "requires": { "cpus": 0.005 },
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": { "command": "true", "time_limit_seconds": 10, "memory_bytes": 1024 }
        }"#;
        assert!(serde_json::from_str::<Manifest>(low_cpu_manifest).is_err());

        let high_conc_manifest = r#"{
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": { "command": "true", "concurrency": 65, "time_limit_seconds": 10, "memory_bytes": 1024 }
        }"#;
        assert!(serde_json::from_str::<Manifest>(high_conc_manifest).is_err());

        let cmd_ref_manifest: Manifest = must(
            serde_json::from_str(
                r#"{
                "objective": { "kind": "single-direction", "direction": "higher" },
                "judge": { "command": "true", "concurrency": 64, "time_limit_seconds": 10, "memory_bytes": 1024 },
                "referee": { "command": "python3 ref.py" }
            }"#,
            ),
            "parse command referee manifest",
        );
        assert!(cmd_ref_manifest.referee.needs_bwrap());
        let bad_kind_sandbox = r#"{
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": { "command": "true", "time_limit_seconds": 10, "memory_bytes": 1024 },
            "referee": { "kind": "relay", "sandbox": "none" }
        }"#;
        assert!(serde_json::from_str::<Manifest>(bad_kind_sandbox).is_err());

        let run = Path::new("/var/tmp/smenos-epsilon-unit");
        assert!(
            parse_config(
                json!({
                    "package": "/var/tmp/smenos-dummy-pkg",
                    "agents": 1,
                    "agent_cpus": 0.005,
                    "model": "gpt-5",
                    "minutes": 5.0,
                    "budget_dollars": 1.0,
                    "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
                }),
                run,
            )
            .is_err()
        );

        let pkg = dummy_package(
            r#"{
                "objective": { "kind": "single-direction", "direction": "higher" },
                "judge": { "command": "true", "time_limit_seconds": 10, "memory_bytes": 1024 }
            }"#,
        );
        let cfg = must(
            parse_config(
                json!({
                    "package": "/var/tmp/smenos-dummy-pkg",
                    "agents": 3,
                    "model": "gpt-5",
                    "leg_dollars": 0.10,
                    "stall_dollars": 0.30,
                    "minutes": 5.0,
                    "budget_dollars": 0.30,
                    "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
                }),
                run,
            ),
            "parse 3 * 0.10 config",
        );
        let _ = must(
            cfg.validate_against_package(&pkg),
            "3 * 0.10 == 0.30 must pass monetary epsilon validation",
        );
    }
}
