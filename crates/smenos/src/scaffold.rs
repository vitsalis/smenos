use crate::auth::validate_account_name;
use crate::config::{
    CONFIG_FILE_NAME, Config, JUDGE_DIRECTORY_NAME, JUDGE_FILE_NAME, PROBLEM_FILE_NAME, Prices,
    Provider, directory_create, duration_fits_instant, file_write_atomic, prices_check,
    resolve_cli_path,
};
use crate::sandbox::{is_bwrap_reserved_path, resolve_via_existing_ancestor};
use serde_json::{Map, Value, json};
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const INIT_PACKAGE_USAGE: &str =
    "smenos init-package <dir> [--objective <single-direction|pareto-frontier|catalog>]";
const INIT_RUN_USAGE: &str = "smenos init <run> --package <dir> [--provider <openai-responses|anthropic|openrouter>] [--model <model>] [--account <name>] [--agents <n>] [--minutes <min>] [--budget-dollars <usd>] [--prices <in,cached,out>]";
const JUDGE_SCRIPT_FILE_NAME: &str = "judge.py";
const DEFAULT_JUDGE_TIME_LIMIT_SECONDS: u64 = 30;
const DEFAULT_JUDGE_MEMORY_BYTES: u64 = 536_870_912;
const DEFAULT_INIT_AGENTS: u32 = 4;
const DEFAULT_INIT_MINUTES: f64 = 30.0;
const DEFAULT_INIT_BUDGET_DOLLARS: f64 = 25.0;
const SECONDS_PER_MINUTE: f64 = 60.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScaffoldObjective {
    SingleDirection,
    ParetoFrontier,
    Catalog,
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

fn parse_prices_flag(raw: &str) -> Result<Prices, String> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 3 {
        return Err(format!(
            "--prices expects three comma-separated numbers <input,cached_input,output>, got {raw:?}"
        ));
    }
    let parse_one = |label: &str, value: &str| -> Result<f64, String> {
        value.trim().parse::<f64>().map_err(|_| {
            format!(
                "--prices {label} value {value:?} is not a number; give dollars per million tokens"
            )
        })
    };
    let prices = Prices {
        input: parse_one("input", parts[0])?,
        cached_input: parse_one("cached_input", parts[1])?,
        output: parse_one("output", parts[2])?,
    };
    prices_check(&prices, None)?;
    Ok(prices)
}

fn problem_template(objective: ScaffoldObjective) -> &'static str {
    match objective {
        ScaffoldObjective::SingleDirection => {
            "# Problem\n\nFind a number `value` in `[-1000, 1000]` that maximizes the judge's bounded objective score (replace this starter task with your own problem and judge).\n\n## Submission\n\nWrite `solution.json` in your working directory containing `{\"value\": <number>}` and submit it:\n\n```sh\nsubmit solution.json\n```\n"
        }
        ScaffoldObjective::ParetoFrontier => {
            "# Problem\n\nDescribe the multi-objective tradeoff and constraints here.\n\n## Submission\n\nWrite `solution.json` in your working directory containing `{\"quality\": <number>, \"cost\": <number>}` and submit it:\n\n```sh\nsubmit solution.json\n```\n"
        }
        ScaffoldObjective::Catalog => {
            "# Problem\n\nDescribe the target system and what constitutes a valid finding.\n\n## Submission\n\nWrite `finding.json` in your working directory containing `{\"dedup_key\": \"<canonical-key>\", \"severity\": \"<high|medium|low>\", \"summary\": \"...\"}` and submit it:\n\n```sh\nsubmit finding.json\n```\n"
        }
    }
}

fn judge_json_template(objective: ScaffoldObjective) -> Value {
    let objective_val = match objective {
        ScaffoldObjective::SingleDirection => json!({
            "kind": "single-direction",
            "direction": "higher",
        }),
        ScaffoldObjective::ParetoFrontier => json!({
            "kind": "pareto-frontier",
            "metrics": {
                "quality": "higher",
                "cost": "lower",
            },
        }),
        ScaffoldObjective::Catalog => json!({
            "kind": "catalog",
        }),
    };
    json!({
        "sandbox": "bwrap",
        "command": "python3 \"$PACKAGE/judge/judge.py\"",
        "objective": objective_val,
        "time_limit_seconds": DEFAULT_JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": DEFAULT_JUDGE_MEMORY_BYTES,
    })
}

fn judge_py_template(objective: ScaffoldObjective) -> &'static str {
    match objective {
        ScaffoldObjective::SingleDirection => {
            "import json\nimport math\nimport pathlib\nimport sys\n\n\ndef reject(notes):\n    print(json.dumps({\"valid\": False, \"failure_reason\": \"invalid_submission\", \"notes\": notes}))\n    sys.exit(0)\n\n\npath = pathlib.Path(\"solution.json\")\nif not path.is_file():\n    reject(\"missing solution.json\")\n\ntry:\n    payload = json.loads(path.read_text(encoding=\"utf-8\"))\nexcept Exception as exc:\n    reject(f\"solution.json is not valid JSON: {exc}\")\n\nif not isinstance(payload, dict) or \"value\" not in payload:\n    reject(\"solution.json must be an object with a numeric 'value' field\")\n\nraw_val = payload[\"value\"]\nif isinstance(raw_val, bool) or not isinstance(raw_val, (int, float)) or not math.isfinite(float(raw_val)):\n    reject(\"'value' must be a finite number\")\n\nx = float(raw_val)\nif x < -1000.0 or x > 1000.0:\n    reject(\"'value' must be between -1000 and 1000\")\n\nmeasure = round(100.0 / (1.0 + (x - 42.5) ** 2), 6)\nprint(json.dumps({\"valid\": True, \"measure\": measure, \"notes\": f\"evaluated value={x} score={measure}\"}))\n"
        }
        ScaffoldObjective::ParetoFrontier => {
            "import json\nimport math\nimport pathlib\nimport sys\n\n\ndef reject(notes):\n    print(json.dumps({\"valid\": False, \"failure_reason\": \"invalid_submission\", \"notes\": notes}))\n    sys.exit(0)\n\n\npath = pathlib.Path(\"solution.json\")\nif not path.is_file():\n    reject(\"missing solution.json\")\n\ntry:\n    payload = json.loads(path.read_text(encoding=\"utf-8\"))\nexcept Exception as exc:\n    reject(f\"solution.json is not valid JSON: {exc}\")\n\nif not isinstance(payload, dict):\n    reject(\"solution.json must be a JSON object\")\n\nmetrics = {}\nfor key in (\"quality\", \"cost\"):\n    if key not in payload:\n        reject(f\"solution.json is missing '{key}'\")\n    val = payload[key]\n    if isinstance(val, bool) or not isinstance(val, (int, float)) or not math.isfinite(float(val)):\n        reject(f\"'{key}' must be a finite number\")\n    metrics[key] = float(val)\n\nprint(json.dumps({\"valid\": True, \"metrics\": metrics, \"notes\": \"evaluated metrics\"}))\n"
        }
        ScaffoldObjective::Catalog => {
            "import json\nimport pathlib\nimport sys\n\n\ndef reject(notes):\n    print(json.dumps({\"valid\": False, \"failure_reason\": \"invalid_submission\", \"notes\": notes}))\n    sys.exit(0)\n\n\npath = pathlib.Path(\"finding.json\")\nif not path.is_file():\n    reject(\"missing finding.json\")\n\ntry:\n    payload = json.loads(path.read_text(encoding=\"utf-8\"))\nexcept Exception as exc:\n    reject(f\"finding.json is not valid JSON: {exc}\")\n\nif not isinstance(payload, dict):\n    reject(\"finding.json must be a JSON object\")\n\ndedup_key = payload.get(\"dedup_key\")\nif not isinstance(dedup_key, str) or not dedup_key.strip() or any(ch.isspace() for ch in dedup_key) or dedup_key == \"-\":\n    reject(\"'dedup_key' must be a non-empty string without whitespace\")\n\nseverity = payload.get(\"severity\", \"medium\")\nif not isinstance(severity, str) or not severity.strip() or any(ch.isspace() or ch in \"=,\" for ch in severity) or severity == \"-\":\n    reject(\"'severity' must be a simple tag token\")\n\nsummary = payload.get(\"summary\", \"verified finding\")\nif not isinstance(summary, str):\n    reject(\"'summary' must be a string\")\n\nprint(json.dumps({\"valid\": True, \"dedup_key\": dedup_key, \"tags\": {\"severity\": severity}, \"notes\": summary}))\n"
        }
    }
}

fn check_bwrap_scaffold_dir(path: &Path, label: &str) -> Result<(), String> {
    if is_bwrap_reserved_path(path) {
        return Err(format!(
            "{label} {} is inside /tmp, /package or a system directory, which the default \"bwrap\" sandbox reserves; choose a directory under your home or project workspace instead",
            path.display()
        ));
    }
    Ok(())
}

fn relative_path_between(from_dir: &Path, to_path: &Path) -> Option<PathBuf> {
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

pub fn init_package(dir_raw: &str, arguments: &[String]) -> Result<(), String> {
    let dir = resolve_cli_path(dir_raw, "package directory")?;
    check_bwrap_scaffold_dir(&dir, "package directory")?;
    let mut objective: Option<ScaffoldObjective> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!(
                "unexpected argument {arg:?}; use `{INIT_PACKAGE_USAGE}`"
            ));
        };
        match flag {
            "--objective" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if objective.is_some() {
                    return Err("--objective was given more than once".to_owned());
                }
                objective = Some(match raw {
                    "single-direction" => ScaffoldObjective::SingleDirection,
                    "pareto-frontier" => ScaffoldObjective::ParetoFrontier,
                    "catalog" => ScaffoldObjective::Catalog,
                    _ => {
                        return Err(format!(
                            "unknown --objective {raw:?}; use single-direction, pareto-frontier or catalog"
                        ));
                    }
                });
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{INIT_PACKAGE_USAGE}`"));
            }
        }
    }
    let objective = objective.unwrap_or(ScaffoldObjective::SingleDirection);
    let problem_path = dir.join(PROBLEM_FILE_NAME);
    let judge_json_path = dir.join(JUDGE_FILE_NAME);
    if std::fs::symlink_metadata(&problem_path).is_ok() {
        return Err(format!(
            "{} already exists; choose a new directory or remove existing package files",
            problem_path.display()
        ));
    }
    if std::fs::symlink_metadata(&judge_json_path).is_ok() {
        return Err(format!(
            "{} already exists; choose a new directory or remove existing package files",
            judge_json_path.display()
        ));
    }
    let judge_dir = dir.join(JUDGE_DIRECTORY_NAME);
    directory_create(&judge_dir)?;
    file_write_atomic(&problem_path, problem_template(objective).as_bytes())?;
    let Ok(mut judge_bytes) = serde_json::to_vec_pretty(&judge_json_template(objective)) else {
        unreachable!("judge template serializes to JSON");
    };
    judge_bytes.push(b'\n');
    file_write_atomic(&judge_json_path, &judge_bytes)?;
    let judge_py_path = judge_dir.join(JUDGE_SCRIPT_FILE_NAME);
    file_write_atomic(&judge_py_path, judge_py_template(objective).as_bytes())?;
    std::fs::set_permissions(&judge_py_path, Permissions::from_mode(0o755))
        .map_err(|error| format!("cannot chmod {}: {error}", judge_py_path.display()))?;
    println!("smenos: initialized package in {}", dir.display());
    Ok(())
}

fn parse_init_provider(raw: &str) -> Result<Provider, String> {
    match raw {
        "openai" | "openai-responses" => Ok(Provider::OpenAiResponses),
        "anthropic" => Ok(Provider::Anthropic),
        "openrouter" => Ok(Provider::OpenRouter),
        _ => Err(format!(
            "unknown --provider {raw:?}; use openai-responses, anthropic or openrouter"
        )),
    }
}

fn default_model_and_prices(provider: Provider) -> (&'static str, Prices) {
    match provider {
        Provider::Anthropic => (
            "claude-opus-4-6",
            Prices {
                input: 5.0,
                cached_input: 0.5,
                output: 25.0,
            },
        ),
        Provider::OpenAiResponses => (
            "gpt-5",
            Prices {
                input: 1.25,
                cached_input: 0.125,
                output: 10.0,
            },
        ),
        Provider::OpenRouter => (
            "openai/gpt-5",
            Prices {
                input: 1.25,
                cached_input: 0.125,
                output: 10.0,
            },
        ),
    }
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

pub fn init_run(run_raw: &str, arguments: &[String]) -> Result<(), String> {
    let run = resolve_cli_path(run_raw, "run directory")?;
    check_bwrap_scaffold_dir(&run, "run directory")?;
    let mut package_raw: Option<String> = None;
    let mut provider: Option<Provider> = None;
    let mut model: Option<String> = None;
    let mut account: Option<String> = None;
    let mut agents: Option<u32> = None;
    let mut minutes: Option<f64> = None;
    let mut budget_dollars: Option<f64> = None;
    let mut prices: Option<Prices> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!(
                "unexpected argument {arg:?}; use `{INIT_RUN_USAGE}`"
            ));
        };
        match flag {
            "--package" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if package_raw.is_some() {
                    return Err("--package was given more than once".to_owned());
                }
                package_raw = Some(raw.to_owned());
            }
            "--provider" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if provider.is_some() {
                    return Err("--provider was given more than once".to_owned());
                }
                provider = Some(parse_init_provider(raw)?);
            }
            "--model" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if model.is_some() {
                    return Err("--model was given more than once".to_owned());
                }
                if raw.trim().is_empty() {
                    return Err("--model is blank; give a non-empty model name".to_owned());
                }
                model = Some(raw.to_owned());
            }
            "--account" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if account.is_some() {
                    return Err("--account was given more than once".to_owned());
                }
                validate_account_name(raw)?;
                account = Some(raw.to_owned());
            }
            "--agents" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if agents.is_some() {
                    return Err("--agents was given more than once".to_owned());
                }
                if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(format!(
                        "--agents is {raw:?}; give an integer of at least 1"
                    ));
                }
                let parsed: u32 = raw
                    .parse()
                    .map_err(|_| format!("--agents is {raw:?}; give an integer of at least 1"))?;
                if parsed == 0 {
                    return Err("--agents is 0; give at least one agent".to_owned());
                }
                agents = Some(parsed);
            }
            "--minutes" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if minutes.is_some() {
                    return Err("--minutes was given more than once".to_owned());
                }
                let parsed: f64 = raw.parse().map_err(|_| {
                    format!("--minutes is {raw:?}; give a finite number above zero")
                })?;
                if !parsed.is_finite() || parsed <= 0.0 {
                    return Err(format!(
                        "--minutes is {raw}; give a finite number above zero"
                    ));
                }
                if Duration::try_from_secs_f64(parsed * SECONDS_PER_MINUTE)
                    .ok()
                    .filter(|dur| duration_fits_instant(*dur))
                    .is_none()
                {
                    return Err(format!(
                        "--minutes is {parsed}, which is too long to time; give fewer"
                    ));
                }
                minutes = Some(parsed);
            }
            "--budget-dollars" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if budget_dollars.is_some() {
                    return Err("--budget-dollars was given more than once".to_owned());
                }
                let parsed: f64 = raw.parse().map_err(|_| {
                    format!("--budget-dollars is {raw:?}; give a finite number above zero")
                })?;
                if !parsed.is_finite() || parsed <= 0.0 {
                    return Err(format!(
                        "--budget-dollars is {raw}; give a finite number above zero"
                    ));
                }
                budget_dollars = Some(parsed);
            }
            "--prices" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if prices.is_some() {
                    return Err("--prices was given more than once".to_owned());
                }
                prices = Some(parse_prices_flag(raw)?);
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{INIT_RUN_USAGE}`"));
            }
        }
    }

    let Some(package_raw) = package_raw.as_deref() else {
        return Err(format!(
            "--package <dir> is required; use `{INIT_RUN_USAGE}`"
        ));
    };
    let config_path = run.join(CONFIG_FILE_NAME);
    if std::fs::symlink_metadata(&config_path).is_ok() {
        return Err(format!(
            "{} already exists; edit it directly or choose a new run directory",
            config_path.display()
        ));
    }

    let package_resolved = resolve_cli_path(package_raw, "--package")?;
    let package_canonical = package_resolved.canonicalize().map_err(|error| {
        format!(
            "cannot use package directory {}: {error}",
            package_resolved.display()
        )
    })?;
    let problem_path = package_canonical.join(PROBLEM_FILE_NAME);
    if !problem_path.is_file() {
        return Err(format!(
            "package {} is missing {}; create it or run `smenos init-package {}`",
            package_canonical.display(),
            PROBLEM_FILE_NAME,
            package_canonical.display()
        ));
    }
    let judge_path = package_canonical.join(JUDGE_FILE_NAME);
    if !judge_path.is_file() {
        return Err(format!(
            "package {} is missing {}; create it or run `smenos init-package {}`",
            package_canonical.display(),
            JUDGE_FILE_NAME,
            package_canonical.display()
        ));
    }
    let run_resolved = resolve_via_existing_ancestor(&run);
    if paths_overlap(&run_resolved, &package_canonical) {
        return Err(format!(
            "the run directory {} and the package directory {} overlap; place the run directory outside the package directory",
            run.display(),
            package_canonical.display()
        ));
    }

    let provider = provider.unwrap_or_default();
    let (default_model, default_prices) = default_model_and_prices(provider);
    let model = model.unwrap_or_else(|| default_model.to_owned());
    let prices = prices.unwrap_or(default_prices);
    let agents = agents.unwrap_or(DEFAULT_INIT_AGENTS);
    let minutes = minutes.unwrap_or(DEFAULT_INIT_MINUTES);
    let budget_dollars = budget_dollars.unwrap_or(DEFAULT_INIT_BUDGET_DOLLARS);

    let package_config_value =
        if !Path::new(package_raw).is_absolute() && !package_raw.starts_with('~') {
            relative_path_between(&run_resolved, &package_canonical)
                .unwrap_or_else(|| package_canonical.clone())
        } else {
            package_canonical.clone()
        };

    let mut obj = Map::new();
    obj.insert(
        "package".to_owned(),
        Value::String(package_config_value.display().to_string()),
    );
    obj.insert(
        "provider".to_owned(),
        Value::String(provider.as_str().to_owned()),
    );
    obj.insert("model".to_owned(), Value::String(model));
    if let Some(account) = account {
        obj.insert("account".to_owned(), Value::String(account));
    }
    obj.insert("agents".to_owned(), json!(agents));
    obj.insert("minutes".to_owned(), json!(minutes));
    obj.insert("budget_dollars".to_owned(), json!(budget_dollars));
    obj.insert("prices".to_owned(), json!(prices));

    directory_create(&run)?;
    let Ok(mut bytes) = serde_json::to_vec_pretty(&Value::Object(obj)) else {
        unreachable!("run config object serializes to JSON");
    };
    bytes.push(b'\n');
    file_write_atomic(&config_path, &bytes)?;
    Config::read(&run)?;
    println!("smenos: initialized run in {}", run.display());
    Ok(())
}
