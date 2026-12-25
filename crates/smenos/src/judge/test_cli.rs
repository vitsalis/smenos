use super::{
    CommitDelta, JUDGE_BWRAP_RESERVED_PATHS, JudgeRuntime, Judging, JudgingOutcome, Outcome,
    PreflightOutcome, Preflighting, Rechecking, combine_recheck_spend, withdraws_wrong,
};
use crate::auth::{
    default_account_for_provider, login_command_hint, resolve_account_auth_file,
    validate_account_name,
};
use crate::config::{
    JudgeProxy, Objective, PROXY_SOCKET_PREFIX, Package, Provider, RECORD_FILE_NAME,
    RESULTS_DIRECTORY_NAME, SandboxMode, directory_create, files_regular,
    is_valid_judge_proxy_name, judge_proxy_env_suffix, resolve_cli_path,
};
use crate::fs_safe::{remove_dir_all_safe, validate_filename};
use crate::proxy::Proxy;
use crate::results::{self, Judged, Score, Verdict, format_tags};
use crate::sandbox::{
    Bwrap, MemoryLimit, OomPolicy, is_bwrap_reserved_path, package_binds_for_agent,
    resolve_via_existing_ancestor,
};
use crate::status::{format_measure, format_sub_cent_dollars};
use agent::auth::validate_auth_file_for_provider;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs::DirBuilder;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const TEST_JUDGE_USAGE: &str = "smenos test-judge <package> [<submission-dir>] [--proxy <name>=<provider>[:<account>]] [--json]";
const TEST_JUDGE_SCRATCH_PREFIX: &str = "smenos-test-judge";
const TEST_JUDGE_DIR_MODE: u32 = 0o700;
const VAR_TMP_DIRECTORY: &str = "/var/tmp";
static TEST_JUDGE_COUNTER: AtomicU64 = AtomicU64::new(0);

struct ScratchGuard {
    path: PathBuf,
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        let _ = remove_dir_all_safe(&self.path);
    }
}

fn parse_provider_cli(raw: &str) -> Result<Provider, String> {
    match raw {
        "openai" | "openai-responses" => Ok(Provider::OpenAiResponses),
        "anthropic" => Ok(Provider::Anthropic),
        "openrouter" => Ok(Provider::OpenRouter),
        other => Err(format!(
            "unknown provider {other:?} in --proxy; expected openai, openai-responses, anthropic or openrouter"
        )),
    }
}

fn parse_proxy_spec(raw: &str) -> Result<(String, Provider, String), String> {
    let Some((name, target)) = raw.split_once('=') else {
        return Err(format!(
            "invalid --proxy value {raw:?}; use <name>=<provider>[:<account>]"
        ));
    };
    if !is_valid_judge_proxy_name(name) {
        return Err(format!(
            "invalid --proxy endpoint name {name:?}; start with [a-z0-9] and use only [a-z0-9_-] up to 64 characters"
        ));
    }
    let (provider_raw, account) = match target.split_once(':') {
        Some((prov, acct)) => {
            validate_account_name(acct)?;
            (prov, Some(acct.to_owned()))
        }
        None => (target, None),
    };
    let provider = parse_provider_cli(provider_raw)?;
    let account = account.unwrap_or_else(|| default_account_for_provider(provider).to_owned());
    Ok((name.to_owned(), provider, account))
}

fn is_forbidden_bwrap_scratch(path: &Path, package_dir: &Path, bwrap: &Bwrap) -> bool {
    is_bwrap_reserved_path(path)
        || bwrap.overlaps_system(path)
        || path.starts_with(package_dir)
        || JUDGE_BWRAP_RESERVED_PATHS.iter().any(|reserved| {
            let reserved = Path::new(reserved);
            path.starts_with(reserved) || reserved.starts_with(path)
        })
}

fn try_create_scratch_under(
    base: &Path,
    package_dir: &Path,
    bwrap: Option<&Bwrap>,
    create_base: bool,
) -> Option<ScratchGuard> {
    if let Some(bwrap) = bwrap {
        let resolved_base = resolve_via_existing_ancestor(base);
        if is_forbidden_bwrap_scratch(&resolved_base, package_dir, bwrap) {
            return None;
        }
    }
    if create_base {
        let parent = base.parent()?;
        if !parent.is_dir() {
            return None;
        }
        let _ = directory_create(base);
    }
    if !base.is_dir() {
        return None;
    }
    let canonical_base = base.canonicalize().ok()?;
    if let Some(bwrap) = bwrap
        && is_forbidden_bwrap_scratch(&canonical_base, package_dir, bwrap)
    {
        return None;
    }
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEST_JUDGE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = canonical_base.join(format!("{TEST_JUDGE_SCRATCH_PREFIX}-{pid}-{seq}"));
        match DirBuilder::new()
            .mode(TEST_JUDGE_DIR_MODE)
            .create(&candidate)
        {
            Ok(()) => {
                let resolved = resolve_via_existing_ancestor(&candidate);
                if let Some(bwrap) = bwrap
                    && is_forbidden_bwrap_scratch(&resolved, package_dir, bwrap)
                {
                    let _ = remove_dir_all_safe(&candidate);
                    return None;
                }
                if directory_create(&resolved.join(RESULTS_DIRECTORY_NAME)).is_err() {
                    let _ = remove_dir_all_safe(&resolved);
                    return None;
                }
                return Some(ScratchGuard { path: resolved });
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

fn create_test_judge_scratch(
    package_dir: &Path,
    bwrap: Option<&Bwrap>,
) -> Result<ScratchGuard, String> {
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        candidates.push((PathBuf::from(runtime), false));
    }
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
        candidates.push((PathBuf::from(cache), true));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        candidates.push((PathBuf::from(home).join(".cache"), true));
    }
    if let Some(tmpdir) = std::env::var_os("TMPDIR").filter(|value| !value.is_empty()) {
        candidates.push((PathBuf::from(tmpdir), false));
    }
    candidates.push((PathBuf::from(VAR_TMP_DIRECTORY), false));
    if let Some(parent) = package_dir.parent() {
        candidates.push((parent.to_path_buf(), false));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push((cwd, false));
    }
    if bwrap.is_none() {
        candidates.push((std::env::temp_dir(), false));
    }
    for (base, create_base) in candidates {
        if let Some(guard) = try_create_scratch_under(&base, package_dir, bwrap, create_base) {
            return Ok(guard);
        }
    }
    Err(
        "cannot create a temporary scratch directory outside /tmp for the \"bwrap\" judge sandbox; set XDG_RUNTIME_DIR or XDG_CACHE_HOME to a writable directory outside /tmp"
            .to_owned(),
    )
}

#[derive(Clone, Copy)]
enum PreflightStageResult {
    NotConfigured,
    Ok,
    Failed,
}

impl PreflightStageResult {
    fn json(self) -> Value {
        match self {
            PreflightStageResult::NotConfigured => Value::Null,
            PreflightStageResult::Ok => json!("ok"),
            PreflightStageResult::Failed => json!("failed"),
        }
    }
}

struct TestJudgeReport<'a> {
    json_mode: bool,
    package_dir: &'a Path,
    submission_dir: &'a Path,
    files: &'a [String],
    preflight: PreflightStageResult,
    judge_stage: &'a str,
    verdict: Option<&'a Verdict>,
    withdraws: &'a [u64],
    spend_dollars: Option<f64>,
    extra_notes: Option<&'a str>,
}

fn emit_test_judge_output(report: TestJudgeReport<'_>) {
    let valid = matches!(report.verdict, Some(Verdict::Valid { .. }));
    let failure_reason = match report.verdict {
        Some(Verdict::Invalid { failure_reason, .. }) => Some(failure_reason.as_str()),
        _ => None,
    };
    let notes = match report.verdict {
        Some(Verdict::Valid { notes, .. })
        | Some(Verdict::Invalid { notes, .. })
        | Some(Verdict::Withdrawn { notes, .. })
        | Some(Verdict::Retracted { notes, .. }) => notes.as_str(),
        None => report.extra_notes.unwrap_or(""),
    };
    if report.json_mode {
        let mut root = Map::new();
        root.insert(
            "package".to_owned(),
            json!(report.package_dir.display().to_string()),
        );
        root.insert(
            "submission_dir".to_owned(),
            json!(report.submission_dir.display().to_string()),
        );
        root.insert("files".to_owned(), json!(report.files));
        root.insert("preflight".to_owned(), report.preflight.json());
        root.insert("judge".to_owned(), json!(report.judge_stage));
        root.insert("valid".to_owned(), json!(valid));
        root.insert("failure_reason".to_owned(), json!(failure_reason));
        if let Some(Verdict::Valid { score, .. }) = report.verdict {
            match score {
                Score::Measure { measure } => {
                    root.insert("measure".to_owned(), json!(measure));
                }
                Score::Metrics { metrics } => {
                    root.insert("metrics".to_owned(), json!(metrics));
                }
                Score::Finding { dedup_key, tags } => {
                    root.insert("dedup_key".to_owned(), json!(dedup_key));
                    root.insert("tags".to_owned(), json!(tags));
                }
            }
        }
        root.insert("withdraws".to_owned(), json!(report.withdraws));
        root.insert("spend_dollars".to_owned(), json!(report.spend_dollars));
        root.insert("notes".to_owned(), json!(notes));
        let Ok(rendered) = serde_json::to_string(&Value::Object(root)) else {
            unreachable!("test-judge JSON object serializes");
        };
        println!("{rendered}");
        return;
    }
    match report.preflight {
        PreflightStageResult::NotConfigured => {}
        PreflightStageResult::Ok => println!("preflight\tok"),
        PreflightStageResult::Failed => println!("preflight\tfailed"),
    }
    match failure_reason {
        Some(reason) => println!("judge\t{} ({reason})", report.judge_stage),
        None => println!("judge\t{}", report.judge_stage),
    }
    if let Some(Verdict::Valid { score, .. }) = report.verdict {
        match score {
            Score::Measure { measure } => {
                println!("measure\t{}", format_measure(*measure));
            }
            Score::Metrics { metrics } => {
                let formatted = metrics
                    .iter()
                    .map(|(name, value)| format!("{name}={}", format_measure(*value)))
                    .collect::<Vec<_>>()
                    .join(" ");
                println!("metrics\t{formatted}");
            }
            Score::Finding { dedup_key, tags } => {
                println!("dedup_key\t{dedup_key}");
                if !tags.is_empty() {
                    println!("tags\t{}", format_tags(tags));
                }
            }
        }
    }
    if !report.withdraws.is_empty() {
        let list = report
            .withdraws
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        println!("withdraws\t{list}");
    }
    if let Some(spend) = report.spend_dollars {
        println!("spend_dollars\t{}", format_sub_cent_dollars(spend));
    }
    if !notes.is_empty() {
        println!("notes:");
        println!("{notes}");
    }
}

fn baseline_record_placeholder(package: &Package) -> Option<Judged> {
    let record_files = package.record.as_ref()?;
    let score = match &package.judge.objective {
        Objective::SingleDirection { .. } => Score::Measure { measure: 0.0 },
        Objective::ParetoFrontier { metrics, .. } => Score::Metrics {
            metrics: metrics.keys().map(|name| (name.clone(), 0.0)).collect(),
        },
        Objective::Catalog => Score::Finding {
            dedup_key: "package-record-baseline".to_owned(),
            tags: BTreeMap::new(),
        },
    };
    Some(Judged {
        number: 0,
        agent: None,
        leg: None,
        leg_number: None,
        at: 0,
        files: record_files.clone(),
        verdict: Verdict::Valid {
            score,
            notes: String::new(),
        },
    })
}

pub fn test_judge_cli(package_raw: &str, arguments: &[String]) -> Result<bool, String> {
    let interrupted = Arc::new(AtomicBool::new(false));
    let closed = Arc::clone(&interrupted);
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        closed.store(true, Ordering::Relaxed);
    });
    test_judge_cli_with_interrupt(package_raw, arguments, &interrupted)
}

fn test_judge_cli_with_interrupt(
    package_raw: &str,
    arguments: &[String],
    interrupted: &AtomicBool,
) -> Result<bool, String> {
    let package_path = resolve_cli_path(package_raw, "package directory")?;
    let mut submission_raw: Option<String> = None;
    let mut proxy_specs: Vec<String> = Vec::new();
    let mut json_mode = false;
    let mut index = 0;
    while index < arguments.len() {
        let arg = arguments[index].as_str();
        if arg == "--json" {
            if json_mode {
                return Err("--json was given more than once".to_owned());
            }
            json_mode = true;
            index += 1;
        } else if arg == "--proxy" {
            let Some(value) = arguments.get(index + 1) else {
                return Err(format!(
                    "--proxy requires <name>=<provider>[:<account>]; use `{TEST_JUDGE_USAGE}`"
                ));
            };
            proxy_specs.push(value.clone());
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--proxy=") {
            proxy_specs.push(value.to_owned());
            index += 1;
        } else if arg.starts_with('-') {
            return Err(format!("unknown flag {arg:?}; use `{TEST_JUDGE_USAGE}`"));
        } else if submission_raw.is_none() {
            submission_raw = Some(arg.to_owned());
            index += 1;
        } else {
            return Err(format!(
                "unexpected argument {arg:?}; use `{TEST_JUDGE_USAGE}`"
            ));
        }
    }

    let package = Package::read(&package_path)?;
    let _ = package_binds_for_agent(&package.directory)?;

    let (submission_dir, testing_package_record) = match submission_raw {
        Some(raw) => {
            let resolved = resolve_cli_path(&raw, "submission directory")?;
            if !resolved.is_dir() {
                if resolved.exists() {
                    return Err(format!(
                        "submission path {} is not a directory",
                        resolved.display()
                    ));
                }
                return Err(format!(
                    "cannot use submission directory {}: directory does not exist",
                    resolved.display()
                ));
            }
            (resolved, false)
        }
        None => {
            let record_dir = package.record_directory();
            if !record_dir.exists() {
                return Err(format!(
                    "no <submission-dir> was given and package {} has no starting record directory {}; create {} with baseline submission files or pass a directory containing candidate submission files: `smenos test-judge {} <submission-dir>`",
                    package.directory.display(),
                    record_dir.display(),
                    record_dir.display(),
                    package.directory.display()
                ));
            }
            if !record_dir.is_dir() {
                return Err(format!("{} is not a directory", record_dir.display()));
            }
            (record_dir, true)
        }
    };
    let files = files_regular(&submission_dir)?;
    for name in &files {
        validate_filename(name)?;
    }
    if matches!(package.judge.objective, Objective::SingleDirection { .. })
        && files.iter().any(|name| name == RECORD_FILE_NAME)
    {
        return Err(format!(
            "{} cannot contain {RECORD_FILE_NAME} on a single-direction package because {RECORD_FILE_NAME} is reserved for record metadata; rename that file",
            submission_dir.display()
        ));
    }

    if !proxy_specs.is_empty() && package.judge.sandbox != SandboxMode::Bwrap {
        return Err(
            "--proxy requires judge sandbox \"bwrap\" in judge.json; set sandbox to \"bwrap\" or omit --proxy"
                .to_owned(),
        );
    }

    let mut parsed_proxies: Vec<(String, Provider, String)> = Vec::with_capacity(proxy_specs.len());
    let mut env_suffixes: BTreeMap<String, String> = BTreeMap::new();
    for spec in &proxy_specs {
        let (name, provider, account) = parse_proxy_spec(spec)?;
        if parsed_proxies.iter().any(|(seen, _, _)| seen == &name) {
            return Err(format!(
                "--proxy endpoint {name:?} was given more than once"
            ));
        }
        let suffix = judge_proxy_env_suffix(&name);
        if let Some(previous) = env_suffixes.insert(suffix.clone(), name.clone()) {
            return Err(format!(
                "--proxy endpoints \"{previous}\" and \"{name}\" both map to {PROXY_SOCKET_PREFIX}{suffix}; rename one so their environment variables are distinct"
            ));
        }
        parsed_proxies.push((name, provider, account));
    }

    let mut judge_proxies: BTreeMap<String, JudgeProxy> = BTreeMap::new();
    for (name, provider, account) in parsed_proxies {
        let auth_file = resolve_account_auth_file(&account)?;
        if !auth_file.exists() {
            return Err(format!(
                "account {account:?} for --proxy {name} is not signed in ({}); run `{}`",
                auth_file.display(),
                login_command_hint(provider, &account)
            ));
        }
        validate_auth_file_for_provider(&auth_file, provider).map_err(|error| {
            format!(
                "account {account:?} for --proxy {name} failed validation: {error}; run `{}`",
                login_command_hint(provider, &account)
            )
        })?;
        judge_proxies.insert(
            name,
            JudgeProxy {
                provider,
                api_base: provider.default_api_base().to_owned(),
                api_base_configured: false,
                auth_account: account,
                account_configured: true,
                auth_file,
                timeout_seconds: None,
            },
        );
    }

    let bwrap = if package.judge.needs_bwrap() {
        Some(Bwrap::find()?)
    } else {
        None
    };
    if let Some(bwrap) = &bwrap
        && bwrap.overlaps_system(&package.directory)
    {
        return Err(format!(
            "package {} overlaps a system directory that bwrap mounts read-only, which would expose judge files at their host path; move the package directory outside system directories, or set sandbox to \"none\"",
            package.directory.display()
        ));
    }
    let judge_memory =
        MemoryLimit::probe(package.judge.memory_bytes, "memory_bytes", OomPolicy::Kill)?;
    let preflight_memory = match &package.judge.preflight {
        Some(preflight) => Some(MemoryLimit::probe(
            preflight.memory_bytes,
            "preflight.memory_bytes",
            OomPolicy::Kill,
        )?),
        None => None,
    };
    let recheck_memory = match &package.judge.recheck {
        Some(recheck) => Some(MemoryLimit::probe(
            recheck.memory_bytes,
            "recheck.memory_bytes",
            OomPolicy::Kill,
        )?),
        None => None,
    };

    let scratch = create_test_judge_scratch(&package.directory, bwrap.as_ref())?;
    let proxy_timeout = package.judge.time_limit_seconds.max(
        package
            .judge
            .recheck
            .as_ref()
            .map_or(0, |recheck| recheck.time_limit_seconds),
    );
    let proxy = if !judge_proxies.is_empty() {
        Some(Proxy::start_judge_only(&judge_proxies, proxy_timeout)?)
    } else {
        None
    };
    let runtime = JudgeRuntime {
        bwrap: bwrap.as_ref(),
        judge_proxy_sockets: proxy.as_ref().map(Proxy::judge_sockets),
        judge_memory: &judge_memory,
        preflight_memory: preflight_memory.as_ref(),
        recheck_memory: recheck_memory.as_ref(),
    };

    let sub_number: u64 = if testing_package_record { 0 } else { 1 };
    let baseline_results: Vec<Judged> = if testing_package_record {
        Vec::new()
    } else {
        baseline_record_placeholder(&package).into_iter().collect()
    };

    let preflight_result = if package.judge.preflight.is_some() {
        match Preflighting::start(
            &scratch.path,
            &package,
            sub_number,
            &submission_dir,
            &files,
            &runtime,
        )?
        .wait_interruptible(&runtime, interrupted)?
        {
            PreflightOutcome::Passed => PreflightStageResult::Ok,
            PreflightOutcome::Rejected(judgment) => {
                emit_test_judge_output(TestJudgeReport {
                    json_mode,
                    package_dir: &package.directory,
                    submission_dir: &submission_dir,
                    files: &files,
                    preflight: PreflightStageResult::Failed,
                    judge_stage: "skipped",
                    verdict: Some(&judgment.verdict),
                    withdraws: &judgment.withdraws,
                    spend_dollars: judgment.spend_dollars,
                    extra_notes: None,
                });
                return Ok(false);
            }
        }
    } else {
        PreflightStageResult::NotConfigured
    };

    let keep_recheck_scratch = package.judge.recheck.is_some();
    let outcome = Judging::start(
        &scratch.path,
        &package,
        sub_number,
        &submission_dir,
        &files,
        keep_recheck_scratch,
        &runtime,
    )?
    .wait_outcome_interruptible(&runtime, interrupted)?;
    match outcome {
        JudgingOutcome::Judged {
            mut judgment,
            recheck_scratch,
        } => {
            if let Some(recheck_scratch) = recheck_scratch {
                let delta = CommitDelta {
                    snapshot_version: 0,
                    current_version: 0,
                    committed: Vec::new(),
                    withdrawn: Vec::new(),
                };
                match Rechecking::start(
                    &scratch.path,
                    &package,
                    sub_number,
                    &submission_dir,
                    &files,
                    recheck_scratch,
                    &judgment,
                    &delta,
                    &runtime,
                )?
                .wait_interruptible(&runtime, interrupted)?
                {
                    Outcome::Judged(recheck_judgment) => {
                        judgment = combine_recheck_spend(judgment.spend_dollars, recheck_judgment);
                    }
                    Outcome::UsageLimit(line) => {
                        emit_test_judge_output(TestJudgeReport {
                            json_mode,
                            package_dir: &package.directory,
                            submission_dir: &submission_dir,
                            files: &files,
                            preflight: preflight_result,
                            judge_stage: "usage_limit",
                            verdict: None,
                            withdraws: &[],
                            spend_dollars: judgment.spend_dollars,
                            extra_notes: line.as_deref(),
                        });
                        return Ok(false);
                    }
                }
            }
            if let Err(why) = results::withdrawable(
                &baseline_results,
                sub_number,
                (!testing_package_record).then_some(1),
                false,
                &judgment.withdraws,
            ) {
                judgment = withdraws_wrong(&why, judgment.spend_dollars);
            }
            let valid = matches!(judgment.verdict, Verdict::Valid { .. });
            let stage = if valid { "valid" } else { "invalid" };
            emit_test_judge_output(TestJudgeReport {
                json_mode,
                package_dir: &package.directory,
                submission_dir: &submission_dir,
                files: &files,
                preflight: preflight_result,
                judge_stage: stage,
                verdict: Some(&judgment.verdict),
                withdraws: &judgment.withdraws,
                spend_dollars: judgment.spend_dollars,
                extra_notes: None,
            });
            Ok(valid)
        }
        JudgingOutcome::UsageLimit(line) => {
            emit_test_judge_output(TestJudgeReport {
                json_mode,
                package_dir: &package.directory,
                submission_dir: &submission_dir,
                files: &files,
                preflight: preflight_result,
                judge_stage: "usage_limit",
                verdict: None,
                withdraws: &[],
                spend_dollars: None,
                extra_notes: line.as_deref(),
            });
            Ok(false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_bwrap_scratch_blocks_judge_mounts_and_allows_xdg_runtime_user_dir() {
        let Ok(bwrap) = Bwrap::find() else {
            return;
        };
        let package_dir = Path::new("/var/tmp/smenos-unit-pkg");
        for blocked in [
            "/tmp",
            "/tmp/sub",
            "/results",
            "/results/sub",
            "/run/smenos-proxy",
            "/run/smenos-proxy/sub",
            "/run/smenos-stage.sh",
            "/run/smenos-recheck",
            "/run/smenos-recheck/sub",
            "/run",
            "/dev",
            "/dev/shm",
            "/proc",
            "/proc/self",
            "/var/tmp/smenos-unit-pkg",
            "/var/tmp/smenos-unit-pkg/cache",
        ] {
            assert!(
                is_forbidden_bwrap_scratch(Path::new(blocked), package_dir, &bwrap),
                "expected {blocked} to be forbidden"
            );
        }
        for allowed in ["/run/user/1000", "/var/tmp", "/home/example/.cache"] {
            assert!(
                !is_forbidden_bwrap_scratch(Path::new(allowed), package_dir, &bwrap),
                "expected {allowed} to be allowed"
            );
        }
    }
}
