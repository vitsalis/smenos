use crate::config::{Prices, Provider, prices_check};
use std::num::NonZeroUsize;
use std::process::ExitCode;

pub const EXIT_FAILED: u8 = 1;
pub const EXIT_USAGE: u8 = 2;
pub const SUPERVISE_COMMAND: &str = "supervise";
pub const AGENT_COMMAND: &str = "agent";
pub const AUTH_COMMAND: &str = "auth";
pub const INIT_PACKAGE_COMMAND: &str = "init-package";
pub const INIT_COMMAND: &str = "init";
pub const CHECK_COMMAND: &str = "check";
pub const RUN_COMMAND: &str = "run";
pub const CONTINUE_COMMAND: &str = "continue";
pub const DRAIN_COMMAND: &str = "drain";
pub const STOP_COMMAND: &str = "stop";
pub const EXTEND_COMMAND: &str = "extend";
pub const REPLACE_COMMAND: &str = "replace";
pub const MODIFY_COMMAND: &str = "modify";
pub const STATUS_COMMAND: &str = "status";
pub const TEST_JUDGE_COMMAND: &str = "test-judge";

macro_rules! init_package_usage {
    () => {
        "smenos init-package <dir> [--objective <single-direction|pareto-frontier|catalog>]"
    };
}
macro_rules! init_run_usage {
    () => {
        "smenos init <run> --package <dir> [--provider <openai|openai-responses|anthropic|openrouter>] [--model <model>] [--account <name>] [--agents <n>] [--minutes <min>] [--budget-dollars <usd>] [--prices <in,cached,out>]"
    };
}
macro_rules! check_usage {
    () => {
        "smenos check <package-or-run> [--json]"
    };
}
macro_rules! auth_login_usage {
    () => {
        "smenos auth login <openai|openai-responses|anthropic|openrouter> [--account <name>] [--chatgpt --client-id <id> [--auth-base <url>]]"
    };
}
macro_rules! auth_list_usage {
    () => {
        "smenos auth list"
    };
}
macro_rules! auth_remove_usage {
    () => {
        "smenos auth remove <account>"
    };
}
macro_rules! run_usage {
    () => {
        "smenos run <run>"
    };
}
macro_rules! continue_usage {
    () => {
        "smenos continue <run>"
    };
}
macro_rules! drain_usage {
    () => {
        "smenos drain <run> [--max-submissions <n>]"
    };
}
macro_rules! stop_usage {
    () => {
        "smenos stop <run>"
    };
}
macro_rules! extend_usage {
    () => {
        "smenos extend <run> [--add-minutes <minutes>] [--budget-dollars <dollars>] [--judge-budget-dollars <dollars>] [--leg-dollars <dollars>] [--stall-dollars <dollars>]"
    };
}
macro_rules! replace_usage {
    () => {
        "smenos replace <run> <agent> [--name <name>] [--brief <file> | --no-brief] [--provider <openai|openai-responses|anthropic|openrouter>] [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] [--account <name>] [--message <text>]"
    };
}
macro_rules! modify_usage {
    () => {
        "smenos modify <run> <agent> [--name <name>] [--brief <file> | --no-brief] [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] [--message <text>] [--restart]"
    };
}
macro_rules! status_usage {
    () => {
        "smenos status <run> [--json]"
    };
}
macro_rules! results_usage {
    () => {
        "smenos results <run> [--valid | --invalid | --id <n>] [--json]"
    };
}
macro_rules! test_judge_usage {
    () => {
        "smenos test-judge <package> [<submission-dir>] [--model <provider>:<model>[:<account>]] [--api-base <url>] [--baton <dir>] [--role <role>] [--expect <valid|invalid>] [--json]"
    };
}
macro_rules! agent_usage {
    () => {
        "smenos agent run <session>"
    };
}

pub const AGENT_USAGE: &str = agent_usage!();
pub const AUTH_LOGIN_USAGE: &str = auth_login_usage!();
pub const AUTH_LIST_USAGE: &str = auth_list_usage!();
pub const AUTH_REMOVE_USAGE: &str = auth_remove_usage!();
pub const AUTH_USAGE: &str = concat!(
    auth_login_usage!(),
    "\n       ",
    auth_list_usage!(),
    "\n       ",
    auth_remove_usage!(),
);
pub const INIT_PACKAGE_USAGE: &str = init_package_usage!();
pub const INIT_RUN_USAGE: &str = init_run_usage!();
pub const CHECK_USAGE: &str = check_usage!();
pub const RUN_USAGE: &str = run_usage!();
pub const CONTINUE_USAGE: &str = continue_usage!();
pub const DRAIN_USAGE: &str = drain_usage!();
pub const STOP_USAGE: &str = stop_usage!();
pub const EXTEND_USAGE: &str = extend_usage!();
pub const REPLACE_USAGE: &str = replace_usage!();
pub const MODIFY_USAGE: &str = modify_usage!();
pub const STATUS_USAGE: &str = status_usage!();
pub const RESULTS_USAGE: &str = results_usage!();
pub const TEST_JUDGE_USAGE: &str = test_judge_usage!();
pub const USAGE: &str = concat!(
    "usage: ",
    init_package_usage!(),
    "\n       ",
    init_run_usage!(),
    "\n       ",
    check_usage!(),
    "\n       ",
    auth_login_usage!(),
    "\n       ",
    auth_list_usage!(),
    "\n       ",
    auth_remove_usage!(),
    "\n       ",
    run_usage!(),
    "\n       ",
    continue_usage!(),
    "\n       ",
    drain_usage!(),
    "\n       ",
    stop_usage!(),
    "\n       ",
    extend_usage!(),
    "\n       ",
    replace_usage!(),
    "\n       ",
    modify_usage!(),
    "\n       ",
    status_usage!(),
    "\n       ",
    results_usage!(),
    "\n       ",
    test_judge_usage!(),
    "\n       ",
    agent_usage!(),
    "\n       smenos --help | -h\n       smenos --version | -V",
);

pub fn is_help_flag(arg: &str) -> bool {
    arg == "-h" || arg == "--help"
}

pub fn has_help_flag(args: &[String], value_flags: &[&str]) -> bool {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if is_help_flag(arg) {
            return true;
        }
        if value_flags.contains(&arg) {
            index += 2;
        } else {
            index += 1;
        }
    }
    false
}

pub fn print_help(usage: &str) -> ExitCode {
    println!("usage: {usage}");
    ExitCode::SUCCESS
}

pub fn usage_error(usage: &str) -> ExitCode {
    eprintln!("usage: {usage}");
    ExitCode::from(EXIT_USAGE)
}

pub fn leading_dash_error(arg: &str, expected: &str, usage: &str) -> ExitCode {
    eprintln!("smenos: unexpected flag {arg:?} where {expected} was expected\nusage: {usage}");
    ExitCode::from(EXIT_USAGE)
}

pub fn split_flag(arg: &str) -> Option<(&str, Option<&str>)> {
    if !arg.starts_with("--") || arg == "--" || arg.starts_with("--=") {
        return None;
    }
    match arg.split_once('=') {
        Some((flag, value)) => Some((flag, Some(value))),
        None => Some((arg, None)),
    }
}

pub fn extract_positional_with_known_flags(
    arguments: &[String],
    bool_flags: &[&str],
    value_flags: &[&str],
) -> Option<(String, Vec<String>)> {
    let mut flags = Vec::new();
    let mut positional: Option<String> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        if let Some((flag, inline)) = split_flag(arg) {
            if bool_flags.contains(&flag) && inline.is_none() {
                flags.push(arg.clone());
                continue;
            }
            if value_flags.contains(&flag) {
                flags.push(arg.clone());
                if inline.is_none() {
                    let val = arguments.get(index)?;
                    index += 1;
                    flags.push(val.clone());
                }
                continue;
            }
            return None;
        }
        if arg.starts_with('-') {
            return None;
        }
        if positional.is_some() {
            return None;
        }
        positional = Some(arg.clone());
    }
    positional.map(|target| (target, flags))
}

pub fn take_flag_value<'a>(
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

pub fn parse_provider_shorthand(raw: &str) -> Option<Provider> {
    match raw {
        "openai" | "openai-responses" => Some(Provider::OpenAiResponses),
        "anthropic" => Some(Provider::Anthropic),
        "openrouter" => Some(Provider::OpenRouter),
        _ => None,
    }
}

pub fn parse_provider_flag(raw: &str) -> Result<Provider, String> {
    parse_provider_shorthand(raw).ok_or_else(|| {
        format!("unknown --provider {raw:?}; use openai-responses, anthropic or openrouter")
    })
}

pub fn parse_prices_flag(raw: &str) -> Result<Prices, String> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 3 && parts.len() != 4 {
        return Err(format!(
            "--prices expects three or four comma-separated numbers <input,cached_input,output[,cache_write]>, got {raw:?}"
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
        cache_write: parts
            .get(3)
            .map(|value| parse_one("cache_write", value))
            .transpose()?,
        output: parse_one("output", parts[2])?,
    };
    prices_check(&prices, None)?;
    Ok(prices)
}

pub fn parse_positive_f64(flag: &str, raw: &str) -> Result<f64, String> {
    let value: f64 = raw
        .parse()
        .map_err(|_| format!("{flag} is {raw:?}; give a finite number above zero"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("{flag} is {raw}; give a finite number above zero"));
    }
    Ok(value)
}

pub fn parse_positive_u32(flag: &str, raw: &str) -> Result<u32, String> {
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

pub fn parse_positive_usize(flag: &str, raw: &str) -> Result<NonZeroUsize, String> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{flag} is {raw:?}; give an integer of at least 1"));
    }
    let value: usize = raw
        .parse()
        .map_err(|_| format!("{flag} is {raw:?}; give an integer of at least 1"))?;
    NonZeroUsize::new(value)
        .ok_or_else(|| format!("{flag} is {raw}; give an integer of at least 1"))
}
