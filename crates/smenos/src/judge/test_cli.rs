use super::{
    BATON_STAGE_NAME, JUDGE_BWRAP_RESERVED_PATHS, JudgeInput, JudgeRuntime, Judging, Judgment,
    Outcome, SUBMISSION_STAGE_NAME, duplicate_finding_for_mode, withdraws_wrong,
};
use crate::auth::{
    default_account_for_provider, resolve_account_auth_file, validate_account_name,
    validate_and_canonicalize_account_auth,
};
use crate::cli::{TEST_JUDGE_USAGE, parse_provider_shorthand, split_flag, take_flag_value};
use crate::config::{
    BASELINE_DIRECTORY_NAME, BatonMode, CATALOG_FILE_NAME, DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS,
    DEFAULT_REASONING_EFFORT, FRONTIER_FILE_NAME, ModelSpec, Objective, Package, Prices, Provider,
    RECORD_FILE_NAME, REJECTED_FILE_NAME, SandboxMode, directory_create, file_write_atomic,
    files_copy, files_regular, resolve_cli_path,
};
use crate::fs_safe::{
    copy_workspace_tree_nofollow, is_real_dir_nofollow, open_dir_nofollow, path_exists_nofollow,
    remove_dir_all_safe, validate_filename,
};
use crate::proxy::Proxy;
use crate::results::{self, FaultKind, Judged, Score};
use crate::sandbox::{
    Bwrap, OomPolicy, ResourceLimit, is_bwrap_reserved_path, package_binds_for_judge,
    resolve_via_existing_ancestor,
};
use crate::spend::TokenCounts;
use crate::status::{collapse_single_line, format_measure, format_sub_cent_dollars};
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs::DirBuilder;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const TEST_JUDGE_SCRATCH_PREFIX: &str = "smenos-test-judge";
const BASELINE_STAGE_NAME: &str = "baseline-submission";
const TEST_JUDGE_DIR_MODE: u32 = 0o700;
const VAR_TMP_DIRECTORY: &str = "/var/tmp";
const DEFAULT_TEST_JUDGE_BUDGET_DOLLARS: f64 = 5.0;
const MAX_BASELINE_ATTEMPTS: u8 = 3;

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
    parse_provider_shorthand(raw).ok_or_else(|| {
        format!(
            "unknown provider {raw:?} in --model; expected openai, openai-responses, anthropic or openrouter"
        )
    })
}

fn parse_test_judge_model_spec(raw: &str) -> Result<ModelSpec, String> {
    let Some((provider_raw, rest)) = raw.split_once(':') else {
        return Err(format!(
            "invalid --model value {raw:?}; use <provider>:<model>[:<account>]"
        ));
    };
    if rest.is_empty() {
        return Err(format!(
            "invalid --model value {raw:?}; use <provider>:<model>[:<account>]"
        ));
    }
    let provider = parse_provider_cli(provider_raw)?;
    let (model_str, account_opt) = match provider {
        Provider::OpenAiResponses | Provider::Anthropic => match rest.split_once(':') {
            Some((model_part, account_part)) => (model_part, Some(account_part)),
            None => (rest, None),
        },
        Provider::OpenRouter => match rest.rsplit_once(':') {
            Some((model_part, suffix)) => {
                let is_variant_tag = !model_part.contains(':')
                    && matches!(
                        suffix,
                        "free" | "extended" | "thinking" | "nitro" | "floor" | "online" | "exacto"
                    )
                    && !resolve_account_auth_file(suffix).is_ok_and(|p| path_exists_nofollow(&p));
                if is_variant_tag {
                    (rest, None)
                } else {
                    (model_part, Some(suffix))
                }
            }
            None => (rest, None),
        },
    };
    let model = model_str.trim();
    if model.is_empty() {
        return Err(format!(
            "invalid --model value {raw:?}; model name cannot be empty"
        ));
    }
    let account = match account_opt {
        Some(acct) => {
            validate_account_name(acct)?;
            acct.to_owned()
        }
        None => default_account_for_provider(provider).to_owned(),
    };
    let auth_file = resolve_account_auth_file(&account)?;
    let auth_file = validate_and_canonicalize_account_auth(&auth_file, &account, provider)?;
    let cap_prices_raw = match provider {
        Provider::Anthropic => Prices {
            input: 5.0,
            cached_input: 0.5,
            cache_write: None,
            output: 25.0,
        },
        Provider::OpenAiResponses | Provider::OpenRouter => Prices {
            input: 2.5,
            cached_input: 0.25,
            cache_write: None,
            output: 15.0,
        },
    };
    let cap_prices = cap_prices_raw.resolved_for_provider(provider);
    Ok(ModelSpec {
        provider,
        configured_provider: Some(provider),
        model: model.to_owned(),
        reasoning_effort: DEFAULT_REASONING_EFFORT.to_owned(),
        api_base: provider.default_api_base().to_owned(),
        api_base_configured: false,
        account,
        account_configured: true,
        auth_file,
        max_output_tokens: (provider == Provider::Anthropic)
            .then_some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS),
        prices: cap_prices,
        prices_raw: cap_prices_raw,
        timeout_seconds: None,
    })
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
                return Some(ScratchGuard { path: resolved });
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

fn create_test_judge_scratch_from(
    candidates: &[(PathBuf, bool)],
    package_dir: &Path,
    bwrap: Option<&Bwrap>,
) -> Result<ScratchGuard, String> {
    for (base, create_base) in candidates {
        if let Some(guard) = try_create_scratch_under(base, package_dir, bwrap, *create_base) {
            return Ok(guard);
        }
    }
    if bwrap.is_some() {
        Err(
            "cannot create a temporary scratch directory outside /tmp for the \"bwrap\" judge sandbox; set XDG_RUNTIME_DIR or XDG_CACHE_HOME to a writable directory outside /tmp"
                .to_owned(),
        )
    } else {
        Err(
            "cannot create a temporary scratch directory for test-judge; set TMPDIR, XDG_RUNTIME_DIR, or XDG_CACHE_HOME to a writable directory"
                .to_owned(),
        )
    }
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
    create_test_judge_scratch_from(&candidates, package_dir, bwrap)
}

fn prepare_empty_baton_dir(baton_dir: &Path, objective: &Objective) -> Result<(), String> {
    directory_create(baton_dir)?;
    file_write_atomic(&baton_dir.join(REJECTED_FILE_NAME), b"[]\n")?;
    match objective {
        Objective::SingleDirection { .. } => {}
        Objective::ParetoFrontier { .. } => {
            file_write_atomic(&baton_dir.join(FRONTIER_FILE_NAME), b"[]\n")?;
        }
        Objective::Catalog { .. } => {
            file_write_atomic(&baton_dir.join(CATALOG_FILE_NAME), b"[]\n")?;
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct TestRecordBatonMeta {
    id: u64,
    measure: f64,
}

#[derive(Serialize)]
struct TestFrontierBatonEntry<'a> {
    id: u64,
    metrics: &'a BTreeMap<String, f64>,
}

#[derive(Serialize)]
struct TestCatalogBatonEntry<'a> {
    id: u64,
    key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    score: Option<f64>,
}

fn check_submission_filenames(
    dir: &Path,
    files: &[String],
    objective: &Objective,
) -> Result<(), String> {
    for name in files {
        validate_filename(name)?;
    }
    if matches!(objective, Objective::SingleDirection { .. }) {
        if files.iter().any(|name| name == RECORD_FILE_NAME) {
            return Err(format!(
                "{} cannot contain {RECORD_FILE_NAME} on a single-direction package because {RECORD_FILE_NAME} is reserved for record metadata; rename that file",
                dir.display()
            ));
        }
        if files.iter().any(|name| name == REJECTED_FILE_NAME) {
            return Err(format!(
                "{} cannot contain {REJECTED_FILE_NAME} on a single-direction package because {REJECTED_FILE_NAME} is reserved for rejected metadata; rename that file",
                dir.display()
            ));
        }
    }
    Ok(())
}

fn settle_test_judgment(
    results: &[Judged],
    number: u64,
    author: Option<u32>,
    baton_mode: BatonMode,
    objective: &Objective,
    judgment: Judgment,
) -> Judgment {
    let spend_dollars = judgment.spend_dollars();
    if let Judgment::Valid {
        score, withdraws, ..
    } = &judgment
    {
        if let Err(why) = results::withdrawable(results, number, withdraws) {
            return withdraws_wrong(&why, spend_dollars);
        }
        if matches!(objective, Objective::Catalog { rank: None })
            && let Score::Finding { key, .. } = score
        {
            let existing = if baton_mode == BatonMode::Blind {
                author.and_then(|agent| {
                    let visible = results::blind_visible_results(results, agent);
                    results::duplicate_key(visible.iter(), key, withdraws)
                })
            } else {
                results::duplicate_key(results.iter(), key, withdraws)
            };
            if let Some(existing) = existing {
                return duplicate_finding_for_mode(key, existing, baton_mode, spend_dollars);
            }
        }
    }
    judgment
}

fn stage_valid_baseline_into_baton(
    staged_baseline: &Path,
    baseline_files: &[String],
    baton_dir: &Path,
    objective: &Objective,
    baseline_judged: &Judged,
) -> Result<(), String> {
    match objective {
        Objective::SingleDirection { .. } => {
            let Some(measure) = baseline_judged.measure() else {
                unreachable!("valid single-direction baseline has measure");
            };
            files_copy(staged_baseline, baseline_files, baton_dir)?;
            let meta = TestRecordBatonMeta { id: 0, measure };
            let Ok(mut meta_bytes) = serde_json::to_vec_pretty(&meta) else {
                unreachable!("record baton metadata serializes");
            };
            meta_bytes.push(b'\n');
            file_write_atomic(&baton_dir.join(RECORD_FILE_NAME), &meta_bytes)?;
        }
        Objective::ParetoFrontier { .. } => {
            let Some(metrics) = baseline_judged.metrics() else {
                unreachable!("valid pareto-frontier baseline has metrics");
            };
            let entry_dir = baton_dir.join("0");
            directory_create(&entry_dir)?;
            files_copy(staged_baseline, baseline_files, &entry_dir)?;
            let meta = [TestFrontierBatonEntry { id: 0, metrics }];
            let Ok(mut meta_bytes) = serde_json::to_vec_pretty(&meta) else {
                unreachable!("frontier baton metadata serializes");
            };
            meta_bytes.push(b'\n');
            file_write_atomic(&baton_dir.join(FRONTIER_FILE_NAME), &meta_bytes)?;
        }
        Objective::Catalog { .. } => {
            let Some((key, score)) = baseline_judged.finding() else {
                unreachable!("valid catalog baseline has finding");
            };
            let entry_dir = baton_dir.join("0");
            directory_create(&entry_dir)?;
            files_copy(staged_baseline, baseline_files, &entry_dir)?;
            let meta = [TestCatalogBatonEntry { id: 0, key, score }];
            let Ok(mut meta_bytes) = serde_json::to_vec_pretty(&meta) else {
                unreachable!("catalog baton metadata serializes");
            };
            meta_bytes.push(b'\n');
            file_write_atomic(&baton_dir.join(CATALOG_FILE_NAME), &meta_bytes)?;
        }
    }
    Ok(())
}

fn evaluate_package_baseline_for_submission(
    scratch_root: &Path,
    package: &Package,
    baton_dir: &Path,
    runtime: &JudgeRuntime<'_>,
    interrupted: &AtomicBool,
) -> Result<Vec<Judged>, String> {
    let Some(baseline_files) = &package.baseline else {
        return Ok(Vec::new());
    };
    let baseline_dir = package.directory.join(BASELINE_DIRECTORY_NAME);
    let _ = open_dir_nofollow(&baseline_dir)
        .map_err(|error| format!("cannot use {}: {error}", baseline_dir.display()))?;
    check_submission_filenames(&baseline_dir, baseline_files, &package.manifest.objective)?;
    let staged_baseline = scratch_root.join(BASELINE_STAGE_NAME);
    directory_create(&staged_baseline)?;
    files_copy(&baseline_dir, baseline_files, &staged_baseline)?;
    let mut raw_judgment: Option<Judgment> = None;
    for attempt in 1..=MAX_BASELINE_ATTEMPTS {
        let input = JudgeInput {
            submission_id: 0,
            agent: None,
            role: None,
            leg: None,
        };
        let outcome = Judging::start(
            scratch_root,
            package,
            input,
            &staged_baseline,
            baton_dir,
            0,
            runtime,
        )?
        .wait_interruptible(runtime, interrupted)?;
        match outcome {
            Outcome::Settled(judgment) => {
                raw_judgment = Some(judgment);
                break;
            }
            Outcome::Retry { feedback } => {
                if attempt == MAX_BASELINE_ATTEMPTS {
                    raw_judgment = Some(Judgment::JudgeFault {
                        fault: FaultKind::JudgeError,
                        feedback: format!(
                            "judge requested retry {MAX_BASELINE_ATTEMPTS} times: {feedback}"
                        ),
                        spend_dollars: None,
                    });
                    break;
                }
            }
            Outcome::UsageLimit(detail) => {
                return Err(format!(
                    "the judge reached its usage limit on the package's baseline ({detail}); try again later"
                ));
            }
        }
    }
    let Some(raw_judgment) = raw_judgment else {
        unreachable!("baseline loop produces a judgment");
    };
    let settled = settle_test_judgment(
        &[],
        0,
        None,
        BatonMode::Observe,
        &package.manifest.objective,
        raw_judgment,
    );
    match settled {
        Judgment::Valid { .. } => {
            let (verdict, _, _) = settled.into_verdict();
            let baseline_judged = Judged {
                number: 0,
                author: None,
                at: 0,
                settled_seq: Some(0),
                judge_spend_dollars: None,
                baton: None,
                files: baseline_files.clone(),
                verdict,
            };
            stage_valid_baseline_into_baton(
                &staged_baseline,
                baseline_files,
                baton_dir,
                &package.manifest.objective,
                &baseline_judged,
            )?;
            Ok(vec![baseline_judged])
        }
        Judgment::Invalid { code, feedback, .. } => {
            let suffix = code
                .as_deref()
                .map_or_else(String::new, |c| format!(" (code: {c})"));
            Err(format!(
                "the judge does not accept the package's baseline ({feedback}); fix {} or remove it{suffix}",
                baseline_dir.display(),
            ))
        }
        Judgment::JudgeFault {
            fault, feedback, ..
        } => Err(format!(
            "the judge faulted on the package's baseline ({feedback}); fix {} or the judge ({})",
            baseline_dir.display(),
            fault.as_str(),
        )),
    }
}

fn emit_test_judge_output(
    json_mode: bool,
    package_dir: &Path,
    submission_dir: &Path,
    files: &[String],
    outcome: &Outcome,
    metered_tokens: Option<TokenCounts>,
) {
    let status = match outcome {
        Outcome::Settled(Judgment::Valid { .. }) => "valid",
        Outcome::Settled(Judgment::Invalid { .. }) => "invalid",
        Outcome::Settled(Judgment::JudgeFault { .. }) => "judge_fault",
        Outcome::Retry { .. } => "retry",
        Outcome::UsageLimit(_) => "usage_limit",
    };
    let is_valid = matches!(outcome, Outcome::Settled(Judgment::Valid { .. }));
    if json_mode {
        let mut root = Map::new();
        root.insert(
            "package".to_owned(),
            json!(package_dir.display().to_string()),
        );
        root.insert(
            "submission_dir".to_owned(),
            json!(submission_dir.display().to_string()),
        );
        root.insert("files".to_owned(), json!(files));
        root.insert("status".to_owned(), json!(status));
        root.insert("judge".to_owned(), json!(status));
        root.insert("valid".to_owned(), json!(is_valid));
        match outcome {
            Outcome::Settled(Judgment::Valid {
                score,
                withdraws,
                feedback,
                summary,
                spend_dollars,
            }) => {
                match score {
                    Score::Measure { measure } => {
                        root.insert("measure".to_owned(), json!(measure));
                        root.insert("score".to_owned(), json!(measure));
                    }
                    Score::Metrics { metrics } => {
                        root.insert("metrics".to_owned(), json!(metrics));
                        root.insert("score".to_owned(), json!(metrics));
                    }
                    Score::Finding { key, score } => {
                        root.insert("key".to_owned(), json!(key));
                        if let Some(val) = score {
                            root.insert("score".to_owned(), json!(val));
                        }
                    }
                }
                root.insert("withdraws".to_owned(), json!(withdraws));
                root.insert("spend_dollars".to_owned(), json!(spend_dollars));
                root.insert("summary".to_owned(), json!(summary));
                root.insert("feedback".to_owned(), json!(feedback));
            }
            Outcome::Settled(Judgment::Invalid {
                code,
                feedback,
                summary,
                spend_dollars,
            }) => {
                root.insert("code".to_owned(), json!(code));
                root.insert("spend_dollars".to_owned(), json!(spend_dollars));
                root.insert("summary".to_owned(), json!(summary));
                root.insert("feedback".to_owned(), json!(feedback));
            }
            Outcome::Settled(Judgment::JudgeFault {
                fault,
                feedback,
                spend_dollars,
            }) => {
                root.insert("fault".to_owned(), json!(fault.as_str()));
                root.insert("spend_dollars".to_owned(), json!(spend_dollars));
                root.insert("feedback".to_owned(), json!(feedback));
            }
            Outcome::Retry { feedback } => {
                root.insert("feedback".to_owned(), json!(feedback));
            }
            Outcome::UsageLimit(message) => {
                root.insert("feedback".to_owned(), json!(message));
            }
        }
        if let Some(tokens) = metered_tokens {
            root.insert("input_tokens".to_owned(), json!(tokens.input_tokens));
            root.insert(
                "cached_input_tokens".to_owned(),
                json!(tokens.cached_input_tokens),
            );
            if tokens.cache_write_input_tokens > 0 {
                root.insert(
                    "cache_write_input_tokens".to_owned(),
                    json!(tokens.cache_write_input_tokens),
                );
            }
            root.insert("output_tokens".to_owned(), json!(tokens.output_tokens));
        }
        let Ok(rendered) = serde_json::to_string(&Value::Object(root)) else {
            unreachable!("test-judge JSON object serializes");
        };
        println!("{rendered}");
        return;
    }
    match outcome {
        Outcome::Settled(Judgment::Valid {
            score,
            withdraws,
            feedback,
            summary,
            spend_dollars,
        }) => {
            println!("judge\tvalid");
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
                Score::Finding { key, score } => {
                    println!("key\t{key}");
                    if let Some(val) = score {
                        println!("score\t{}", format_measure(*val));
                    }
                }
            }
            if !withdraws.is_empty() {
                let list = withdraws
                    .iter()
                    .map(u64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                println!("withdraws\t{list}");
            }
            if let Some(spend) = spend_dollars {
                println!("spend_dollars\t{}", format_sub_cent_dollars(*spend));
            }
            if let Some(tokens) = metered_tokens {
                println!(
                    "tokens\tin={} cached={} out={}",
                    tokens.input_tokens, tokens.cached_input_tokens, tokens.output_tokens
                );
            }
            if let Some(sum) = summary
                && !sum.is_empty()
            {
                println!("summary\t{}", collapse_single_line(sum));
            }
            if !feedback.is_empty() {
                println!("feedback:");
                println!("{feedback}");
            }
        }
        Outcome::Settled(Judgment::Invalid {
            code,
            feedback,
            summary,
            spend_dollars,
        }) => {
            match code {
                Some(c) => println!("judge\tinvalid ({c})"),
                None => println!("judge\tinvalid"),
            }
            if let Some(spend) = spend_dollars {
                println!("spend_dollars\t{}", format_sub_cent_dollars(*spend));
            }
            if let Some(tokens) = metered_tokens {
                println!(
                    "tokens\tin={} cached={} out={}",
                    tokens.input_tokens, tokens.cached_input_tokens, tokens.output_tokens
                );
            }
            if let Some(sum) = summary
                && !sum.is_empty()
            {
                println!("summary\t{}", collapse_single_line(sum));
            }
            if !feedback.is_empty() {
                println!("feedback:");
                println!("{feedback}");
            }
        }
        Outcome::Settled(Judgment::JudgeFault {
            fault,
            feedback,
            spend_dollars,
        }) => {
            println!("judge\tjudge_fault ({})", fault.as_str());
            if let Some(spend) = spend_dollars {
                println!("spend_dollars\t{}", format_sub_cent_dollars(*spend));
            }
            if let Some(tokens) = metered_tokens {
                println!(
                    "tokens\tin={} cached={} out={}",
                    tokens.input_tokens, tokens.cached_input_tokens, tokens.output_tokens
                );
            }
            if !feedback.is_empty() {
                println!("feedback:");
                println!("{feedback}");
            }
        }
        Outcome::Retry { feedback } => {
            println!("judge\tretry");
            if let Some(tokens) = metered_tokens {
                println!(
                    "tokens\tin={} cached={} out={}",
                    tokens.input_tokens, tokens.cached_input_tokens, tokens.output_tokens
                );
            }
            if !feedback.is_empty() {
                println!("feedback:");
                println!("{feedback}");
            }
        }
        Outcome::UsageLimit(message) => {
            println!("judge\tusage_limit");
            if let Some(tokens) = metered_tokens {
                println!(
                    "tokens\tin={} cached={} out={}",
                    tokens.input_tokens, tokens.cached_input_tokens, tokens.output_tokens
                );
            }
            if !message.is_empty() {
                println!("feedback:");
                println!("{message}");
            }
        }
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExpectedVerdict {
    Valid,
    Invalid,
}

fn test_judge_cli_with_interrupt(
    package_raw: &str,
    arguments: &[String],
    interrupted: &AtomicBool,
) -> Result<bool, String> {
    let package_path = resolve_cli_path(package_raw, "package directory")?;
    let mut submission_raw: Option<String> = None;
    let mut model_raw: Option<String> = None;
    let mut api_base_raw: Option<String> = None;
    let mut baton_raw: Option<String> = None;
    let mut role_raw: Option<String> = None;
    let mut expect_mode: ExpectedVerdict = ExpectedVerdict::Valid;
    let mut expect_given = false;
    let mut json_mode = false;
    let mut index = 0;
    while index < arguments.len() {
        let arg = arguments[index].as_str();
        index += 1;
        if let Some((flag, inline)) = split_flag(arg) {
            match flag {
                "--json" => {
                    if inline.is_some() {
                        return Err("--json does not take a value".to_owned());
                    }
                    if json_mode {
                        return Err("--json was given more than once".to_owned());
                    }
                    json_mode = true;
                }
                "--model" => {
                    if model_raw.is_some() {
                        return Err("--model was given more than once".to_owned());
                    }
                    let value =
                        take_flag_value(flag, inline, arguments, &mut index).map_err(|_| {
                            format!(
                                "--model requires <provider>:<model>[:<account>]; use `{TEST_JUDGE_USAGE}`"
                            )
                        })?;
                    model_raw = Some(value.to_owned());
                }
                "--api-base" => {
                    if api_base_raw.is_some() {
                        return Err("--api-base was given more than once".to_owned());
                    }
                    let value = take_flag_value(flag, inline, arguments, &mut index)?;
                    if value.trim().is_empty() {
                        return Err("--api-base is blank; give a valid API base URL".to_owned());
                    }
                    crate::proxy::validate_base_url(value)
                        .map_err(|error| format!("--api-base is not a valid URL: {error}"))?;
                    api_base_raw = Some(value.to_owned());
                }
                "--baton" => {
                    if baton_raw.is_some() {
                        return Err("--baton was given more than once".to_owned());
                    }
                    let value = take_flag_value(flag, inline, arguments, &mut index)?;
                    baton_raw = Some(value.to_owned());
                }
                "--role" => {
                    if role_raw.is_some() {
                        return Err("--role was given more than once".to_owned());
                    }
                    let value = take_flag_value(flag, inline, arguments, &mut index)?;
                    if value.trim().is_empty() {
                        return Err(
                            "--role is blank; give a role declared in manifest.json".to_owned()
                        );
                    }
                    role_raw = Some(value.to_owned());
                }
                "--expect" => {
                    if expect_given {
                        return Err("--expect was given more than once".to_owned());
                    }
                    let value = take_flag_value(flag, inline, arguments, &mut index)?;
                    expect_mode = match value {
                        "valid" => ExpectedVerdict::Valid,
                        "invalid" => ExpectedVerdict::Invalid,
                        _ => {
                            return Err(format!(
                                "unknown --expect {value:?}; use valid or invalid"
                            ));
                        }
                    };
                    expect_given = true;
                }
                _ => {
                    return Err(format!("unknown flag {arg:?}; use `{TEST_JUDGE_USAGE}`"));
                }
            }
        } else if arg.starts_with('-') {
            return Err(format!("unknown flag {arg:?}; use `{TEST_JUDGE_USAGE}`"));
        } else if submission_raw.is_none() {
            submission_raw = Some(arg.to_owned());
        } else {
            return Err(format!(
                "unexpected argument {arg:?}; use `{TEST_JUDGE_USAGE}`"
            ));
        }
    }

    let package = Package::read(&package_path)?;
    if package.manifest.judge.needs_bwrap() {
        let _ = package_binds_for_judge(&package.directory)?;
    }

    let (user_submission_dir, testing_package_baseline) = match submission_raw {
        Some(raw) => {
            let resolved = resolve_cli_path(&raw, "submission directory")?;
            let _ = open_dir_nofollow(&resolved).map_err(|error| {
                format!(
                    "cannot use submission directory {}: {error}",
                    resolved.display()
                )
            })?;
            (resolved, false)
        }
        None => {
            let baseline_dir = package.directory.join(BASELINE_DIRECTORY_NAME);
            if package.baseline.is_none() {
                return Err(format!(
                    "no submission directory was given and {} does not exist; pass <submission-dir>: `{TEST_JUDGE_USAGE}`",
                    baseline_dir.display()
                ));
            }
            let _ = open_dir_nofollow(&baseline_dir)
                .map_err(|error| format!("cannot use {}: {error}", baseline_dir.display()))?;
            (baseline_dir, true)
        }
    };
    let files = files_regular(&user_submission_dir)?;
    check_submission_filenames(&user_submission_dir, &files, &package.manifest.objective)?;

    if api_base_raw.is_some() && model_raw.is_none() {
        return Err("--api-base requires --model <provider>:<model>[:<account>]".to_owned());
    }
    if model_raw.is_some() && package.manifest.judge.sandbox != SandboxMode::Bwrap {
        return Err(
            "--model requires judge sandbox \"bwrap\" in manifest.json; set sandbox to \"bwrap\" or omit --model"
                .to_owned(),
        );
    }
    let resolved_role = match &role_raw {
        Some(requested) => {
            let Some((declared, mode)) = package
                .manifest
                .roles
                .iter()
                .find(|(name, _)| name == requested)
            else {
                let names: Vec<&str> = package
                    .manifest
                    .roles
                    .iter()
                    .map(|(n, _)| n.as_str())
                    .collect();
                return Err(format!(
                    "unknown --role {requested:?}; package declares roles: {}",
                    names.join(", ")
                ));
            };
            Some((declared.as_str(), *mode))
        }
        None => None,
    };
    let user_baton_dir = match &baton_raw {
        Some(raw) => {
            if testing_package_baseline {
                return Err("--baton requires an explicit <submission-dir>".to_owned());
            }
            let resolved = resolve_cli_path(raw, "--baton directory")?;
            if !is_real_dir_nofollow(&resolved)? {
                return Err(format!(
                    "cannot use --baton directory {}: directory does not exist",
                    resolved.display()
                ));
            }
            Some(resolved)
        }
        None => None,
    };
    let mut judge_model_spec = match &model_raw {
        Some(raw) => Some(parse_test_judge_model_spec(raw)?),
        None => None,
    };
    if let (Some(spec), Some(custom_base)) = (&mut judge_model_spec, api_base_raw) {
        spec.api_base = custom_base;
        spec.api_base_configured = true;
    }

    let bwrap = if package.manifest.judge.needs_bwrap() {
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
    let judge_memory = ResourceLimit::new(
        Some(package.manifest.judge.memory_bytes),
        None,
        OomPolicy::Kill,
    )?;

    let scratch = create_test_judge_scratch(&package.directory, bwrap.as_ref())?;
    let staged_submission = scratch.path.join(SUBMISSION_STAGE_NAME);
    directory_create(&staged_submission)?;
    files_copy(&user_submission_dir, &files, &staged_submission)?;
    let baton_dir = scratch.path.join(BATON_STAGE_NAME);
    prepare_empty_baton_dir(&baton_dir, &package.manifest.objective)?;
    if let Some(custom_baton) = &user_baton_dir {
        copy_workspace_tree_nofollow(custom_baton, &baton_dir)?;
    }

    let proxy = match &judge_model_spec {
        Some(spec) => Some(Proxy::start_judge_only(
            spec,
            1,
            DEFAULT_TEST_JUDGE_BUDGET_DOLLARS,
            package.manifest.judge.time_limit_seconds,
        )?),
        None => None,
    };
    let runtime = JudgeRuntime {
        bwrap: bwrap.as_ref(),
        proxy: proxy.as_ref(),
        judge_model: judge_model_spec.as_ref(),
        judge_prices: None,
        judge_memory: judge_memory.as_ref(),
    };
    let (sub_number, input, baton_mode, prior_results) = if testing_package_baseline {
        (
            0_u64,
            JudgeInput {
                submission_id: 0,
                agent: None,
                role: None,
                leg: None,
            },
            BatonMode::Observe,
            Vec::new(),
        )
    } else {
        let prior = if user_baton_dir.is_some() {
            Vec::new()
        } else {
            evaluate_package_baseline_for_submission(
                &scratch.path,
                &package,
                &baton_dir,
                &runtime,
                interrupted,
            )?
        };
        let (role_name, role_baton) = match resolved_role {
            Some((r, m)) => (Some(r), m),
            None => {
                let first_role = package.manifest.roles.first();
                (
                    first_role.map(|(r, _)| r.as_str()),
                    first_role.map_or(BatonMode::Observe, |(_, mode)| *mode),
                )
            }
        };
        (
            1_u64,
            JudgeInput {
                submission_id: 1,
                agent: Some(1),
                role: role_name,
                leg: Some(1),
            },
            role_baton,
            prior,
        )
    };
    let sub_author = input.agent;
    let mut outcome = Judging::start(
        &scratch.path,
        &package,
        input,
        &staged_submission,
        &baton_dir,
        0,
        &runtime,
    )?
    .wait_interruptible(&runtime, interrupted)?;
    if let Outcome::Settled(judgment) = outcome {
        outcome = Outcome::Settled(settle_test_judgment(
            &prior_results,
            sub_number,
            sub_author,
            baton_mode,
            &package.manifest.objective,
            judgment,
        ));
    }
    let metered_tokens = match &proxy {
        Some(active_proxy) => {
            let _ = active_proxy.judge_spent_dollars()?;
            let _ = active_proxy.judge_total_tokens();
            Some(active_proxy.latest_judge_slot_tokens(0))
        }
        None => None,
    };
    let matched_expectation = match expect_mode {
        ExpectedVerdict::Valid => matches!(outcome, Outcome::Settled(Judgment::Valid { .. })),
        ExpectedVerdict::Invalid => matches!(outcome, Outcome::Settled(Judgment::Invalid { .. })),
    };
    emit_test_judge_output(
        json_mode,
        &package.directory,
        &user_submission_dir,
        &files,
        &outcome,
        metered_tokens,
    );
    Ok(matched_expectation)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_test_judge_scratch_error_matches_sandbox_mode() {
        let missing = PathBuf::from("/nonexistent/smenos-test-judge-scratch-missing");
        let pkg = PathBuf::from("/nonexistent/pkg");
        let candidates = [(missing, false)];

        let none_err = match create_test_judge_scratch_from(&candidates, &pkg, None) {
            Ok(_) => panic!("expected scratch error with nonexistent candidates"),
            Err(err) => err,
        };
        assert!(
            !none_err.contains("bwrap") && !none_err.contains("outside /tmp"),
            "sandbox=none scratch error must not cite bwrap or outside /tmp: {none_err}"
        );
        assert!(
            none_err.contains("TMPDIR"),
            "sandbox=none scratch error should suggest TMPDIR: {none_err}"
        );

        if let Ok(bwrap) = Bwrap::find() {
            let bwrap_err = match create_test_judge_scratch_from(&candidates, &pkg, Some(&bwrap)) {
                Ok(_) => panic!("expected bwrap scratch error with nonexistent candidates"),
                Err(err) => err,
            };
            assert!(
                bwrap_err.contains("bwrap") && bwrap_err.contains("outside /tmp"),
                "sandbox=bwrap scratch error must cite bwrap and outside /tmp: {bwrap_err}"
            );
        }
    }
}
