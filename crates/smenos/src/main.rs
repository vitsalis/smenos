mod auth;
mod cli;
mod config;
mod events;
mod fs_safe;
mod judge;
mod proxy;
mod referee;
mod results;
mod sandbox;
mod scaffold;
mod session_dir;
mod spend;
mod spool;
mod status;
mod supervise;

use cli::{
    AGENT_COMMAND, AGENT_USAGE, AUTH_COMMAND, AUTH_LIST_USAGE, AUTH_LOGIN_USAGE, AUTH_REMOVE_USAGE,
    AUTH_USAGE, CHECK_COMMAND, CHECK_USAGE, CONTINUE_COMMAND, CONTINUE_USAGE, DRAIN_COMMAND,
    DRAIN_USAGE, EXIT_FAILED, EXIT_USAGE, EXTEND_COMMAND, EXTEND_USAGE, INIT_COMMAND,
    INIT_PACKAGE_COMMAND, INIT_PACKAGE_USAGE, INIT_RUN_USAGE, MODIFY_COMMAND, MODIFY_USAGE,
    REPLACE_COMMAND, REPLACE_USAGE, RESULTS_USAGE, RUN_COMMAND, RUN_USAGE, STATUS_COMMAND,
    STATUS_USAGE, STOP_COMMAND, STOP_USAGE, SUPERVISE_COMMAND, TEST_JUDGE_COMMAND,
    TEST_JUDGE_USAGE, USAGE, extract_positional_with_known_flags, has_help_flag, is_help_flag,
    leading_dash_error, print_help, usage_error,
};
use config::{RESULTS_COMMAND, SUBMIT_COMMAND, resolve_cli_path};
use std::ffi::OsStr;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use supervise::Part;

fn run_supervised(
    part: &str,
    target: &OsStr,
    extra: &[String],
    label: &str,
) -> Result<ExitCode, String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("cannot find this program: {error}"))?;
    let mut child = Command::new(executable)
        .arg(SUPERVISE_COMMAND)
        .arg(part)
        .arg(target)
        .args(extra)
        .process_group(0)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start {label}: {error}"))?;
    let _open_while_alive = child.stdin.take();
    let status = child
        .wait()
        .map_err(|error| format!("cannot wait for {label}: {error}"))?;
    match status.code() {
        Some(0) => Ok(ExitCode::SUCCESS),
        Some(code) => Ok(ExitCode::from(u8::try_from(code).unwrap_or(EXIT_FAILED))),
        None => Err(format!("{label} ended with {status}")),
    }
}

fn run(part: &str, directory: &str, extra: &[String]) -> Result<ExitCode, String> {
    let resolved = resolve_cli_path(directory, "run directory")?;
    run_supervised(part, resolved.as_os_str(), extra, "the supervisor")
}

fn finish_exit(result: Result<ExitCode, String>) -> Result<Result<(), String>, ExitCode> {
    match result {
        Ok(code) => Err(code),
        Err(error) => Ok(Err(error)),
    }
}

fn parse_positionals<'a, const N: usize>(
    args: &'a [String],
    expected: [&str; N],
    value_flags: &[&str],
    allow_flags: bool,
    usage: &str,
) -> Result<([&'a str; N], &'a [String]), ExitCode> {
    if has_help_flag(args, value_flags) {
        return Err(print_help(usage));
    }
    if !allow_flags && args.len() != N {
        return Err(usage_error(usage));
    }
    for (arg, label) in args.iter().zip(expected) {
        if arg.starts_with('-') {
            return Err(leading_dash_error(arg, label, usage));
        }
    }
    if args.len() < N {
        return Err(usage_error(usage));
    }
    let positionals = std::array::from_fn(|index| args[index].as_str());
    Ok((positionals, &args[N..]))
}

fn parse_flexible_positional(
    args: &[String],
    expected: &str,
    bool_flags: &[&str],
    value_flags: &[&str],
    usage: &str,
) -> Result<(String, Vec<String>), ExitCode> {
    if has_help_flag(args, value_flags) {
        return Err(print_help(usage));
    }
    match args {
        [target, flags @ ..] if !target.starts_with('-') => Ok((target.clone(), flags.to_vec())),
        [first, ..] if first.starts_with('-') => {
            extract_positional_with_known_flags(args, bool_flags, value_flags)
                .ok_or_else(|| leading_dash_error(first, expected, usage))
        }
        _ => Err(usage_error(usage)),
    }
}

fn dispatch(invoked: &str, rest: &[String]) -> Result<Result<(), String>, ExitCode> {
    match (invoked, rest) {
        (SUBMIT_COMMAND, arguments) => Ok(spool::submit(arguments)),
        (RESULTS_COMMAND, arguments) => Ok(spool::results(arguments)),
        (_, [flag]) if is_help_flag(flag) => {
            println!("{USAGE}");
            Err(ExitCode::SUCCESS)
        }
        (_, [flag]) if flag == "-V" || flag == "--version" => {
            println!("smenos {}", env!("CARGO_PKG_VERSION"));
            Err(ExitCode::SUCCESS)
        }
        (_, [command, arguments @ ..]) if command == AGENT_COMMAND => match arguments {
            [flag] if is_help_flag(flag) => Err(print_help(AGENT_USAGE)),
            [sub, tail @ ..] if sub == RUN_COMMAND => {
                let ([session], _) =
                    parse_positionals(tail, ["<session>"], &[], false, AGENT_USAGE)?;
                let resolved = match resolve_cli_path(session, "session directory") {
                    Ok(path) => path,
                    Err(error) => {
                        eprintln!("agent: {error}");
                        return Err(ExitCode::from(EXIT_FAILED));
                    }
                };
                Err(agent::run_session_cli(&resolved))
            }
            _ => Err(usage_error(AGENT_USAGE)),
        },
        (_, [command, arguments @ ..]) if command == AUTH_COMMAND => match arguments {
            [flag] if is_help_flag(flag) => Err(print_help(AUTH_USAGE)),
            [sub, tail @ ..] if sub == "login" => {
                let ([provider], flags) = parse_positionals(
                    tail,
                    ["<provider>"],
                    &["--account", "--client-id", "--auth-base"],
                    true,
                    AUTH_LOGIN_USAGE,
                )?;
                Ok(auth::login(provider, flags))
            }
            [sub, tail @ ..] if sub == "list" => {
                let ([], _) = parse_positionals(tail, [], &[], false, AUTH_LIST_USAGE)?;
                Ok(auth::list())
            }
            [sub, tail @ ..] if sub == "remove" => {
                let ([account], _) =
                    parse_positionals(tail, ["<account>"], &[], false, AUTH_REMOVE_USAGE)?;
                Ok(auth::remove(account))
            }
            _ => Err(usage_error(AUTH_USAGE)),
        },
        (_, [command, arguments @ ..]) if command == INIT_PACKAGE_COMMAND => {
            let ([directory], flags) = parse_positionals(
                arguments,
                ["<dir>"],
                &["--objective"],
                true,
                INIT_PACKAGE_USAGE,
            )?;
            Ok(scaffold::init_package(directory, flags))
        }
        (_, [command, arguments @ ..]) if command == INIT_COMMAND => {
            let ([directory], flags) = parse_positionals(
                arguments,
                ["<run>"],
                &[
                    "--package",
                    "--provider",
                    "--model",
                    "--account",
                    "--agents",
                    "--minutes",
                    "--budget-dollars",
                    "--prices",
                ],
                true,
                INIT_RUN_USAGE,
            )?;
            Ok(scaffold::init_run(directory, flags))
        }
        (_, [command, arguments @ ..]) if command == CHECK_COMMAND => {
            let (target, flags) = parse_flexible_positional(
                arguments,
                "<package-or-run>",
                &["--json"],
                &[],
                CHECK_USAGE,
            )?;
            let wants_json = flags.iter().any(|arg| arg == "--json");
            Err(match scaffold::check_cli(&target, &flags) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) if wants_json => {
                    let report = serde_json::json!({
                        "status": "error",
                        "error": error,
                    });
                    if let Ok(rendered) = serde_json::to_string_pretty(&report) {
                        println!("{rendered}");
                    }
                    ExitCode::from(EXIT_FAILED)
                }
                Err(error) => {
                    eprintln!("smenos: {error}");
                    ExitCode::from(EXIT_FAILED)
                }
            })
        }
        (_, [command, arguments @ ..]) if command == RUN_COMMAND || command == CONTINUE_COMMAND => {
            let usage = if command == RUN_COMMAND {
                RUN_USAGE
            } else {
                CONTINUE_USAGE
            };
            let ([directory], _) = parse_positionals(arguments, ["<run>"], &[], false, usage)?;
            finish_exit(run(command, directory, &[]))
        }
        (_, [command, arguments @ ..]) if command == DRAIN_COMMAND => {
            let ([directory], flags) = parse_positionals(
                arguments,
                ["<run>"],
                &["--max-submissions"],
                true,
                DRAIN_USAGE,
            )?;
            finish_exit(
                supervise::parse_drain_args(flags)
                    .and_then(|_| run(DRAIN_COMMAND, directory, flags)),
            )
        }
        (_, [command, arguments @ ..]) if command == STOP_COMMAND => {
            let ([directory], flags) =
                parse_positionals(arguments, ["<run>"], &[], true, STOP_USAGE)?;
            Ok(supervise::stop(directory, flags))
        }
        (_, [command, part, directory]) if command == SUPERVISE_COMMAND && part == RUN_COMMAND => {
            Ok(supervise::run(Path::new(directory), Part::First))
        }
        (_, [command, part, directory])
            if command == SUPERVISE_COMMAND && part == CONTINUE_COMMAND =>
        {
            Ok(supervise::run(Path::new(directory), Part::Next))
        }
        (_, [command, part, directory, arguments @ ..])
            if command == SUPERVISE_COMMAND && part == DRAIN_COMMAND =>
        {
            Ok(
                supervise::parse_drain_args(arguments).and_then(|max_submissions| {
                    supervise::run(Path::new(directory), Part::Drain { max_submissions })
                }),
            )
        }
        (_, [command, part, package, flags @ ..])
            if command == SUPERVISE_COMMAND && part == TEST_JUDGE_COMMAND =>
        {
            finish_exit(judge::test_judge_cli(package, flags).map(|ok| {
                if ok {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(EXIT_FAILED)
                }
            }))
        }
        (_, [command, arguments @ ..]) if command == REPLACE_COMMAND => {
            let ([directory, agent], flags) = parse_positionals(
                arguments,
                ["<run>", "<agent>"],
                &[
                    "--name",
                    "--brief",
                    "--provider",
                    "--model",
                    "--reasoning-effort",
                    "--prices",
                    "--account",
                    "--message",
                ],
                true,
                REPLACE_USAGE,
            )?;
            Ok(supervise::replace(Path::new(directory), agent, flags))
        }
        (_, [command, arguments @ ..]) if command == MODIFY_COMMAND => {
            let ([directory, agent], flags) = parse_positionals(
                arguments,
                ["<run>", "<agent>"],
                &[
                    "--name",
                    "--brief",
                    "--model",
                    "--reasoning-effort",
                    "--prices",
                    "--message",
                ],
                true,
                MODIFY_USAGE,
            )?;
            Ok(supervise::modify(Path::new(directory), agent, flags))
        }
        (_, [command, arguments @ ..]) if command == EXTEND_COMMAND => {
            let ([directory], flags) = parse_positionals(
                arguments,
                ["<run>"],
                &[
                    "--add-minutes",
                    "--budget-dollars",
                    "--judge-budget-dollars",
                    "--leg-dollars",
                    "--stall-dollars",
                ],
                true,
                EXTEND_USAGE,
            )?;
            Ok(supervise::extend(Path::new(directory), flags))
        }
        (_, [command, arguments @ ..]) if command == STATUS_COMMAND => {
            let (directory, flags) =
                parse_flexible_positional(arguments, "<run>", &["--json"], &[], STATUS_USAGE)?;
            Ok(status::print_cli(&directory, &flags))
        }
        (_, [command, arguments @ ..]) if command == RESULTS_COMMAND => {
            let (directory, flags) = parse_flexible_positional(
                arguments,
                "<run>",
                &["--valid", "--invalid", "--json"],
                &["--id"],
                RESULTS_USAGE,
            )?;
            Ok(results::print_cli(&directory, &flags))
        }
        (_, [command, arguments @ ..]) if command == TEST_JUDGE_COMMAND => {
            let ([package], flags) = parse_positionals(
                arguments,
                ["<package>"],
                &["--model", "--api-base", "--baton", "--role", "--expect"],
                true,
                TEST_JUDGE_USAGE,
            )?;
            finish_exit(run_supervised(
                TEST_JUDGE_COMMAND,
                OsStr::new(package),
                flags,
                "test-judge worker",
            ))
        }
        _ => {
            eprintln!("{USAGE}");
            Err(ExitCode::from(EXIT_USAGE))
        }
    }
}

fn main() -> ExitCode {
    let mut arguments = std::env::args_os();
    let invoked_raw = arguments.next().unwrap_or_default();
    let invoked = Path::new(&invoked_raw)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let mut rest = Vec::new();
    for raw in arguments {
        let Ok(arg) = raw.into_string() else {
            eprintln!("smenos: command-line argument is not valid UTF-8; pass UTF-8 arguments");
            return ExitCode::from(EXIT_FAILED);
        };
        rest.push(arg);
    }
    match dispatch(&invoked, &rest) {
        Err(code) => code,
        Ok(Ok(())) => ExitCode::SUCCESS,
        Ok(Err(error)) => {
            eprintln!("smenos: {error}");
            ExitCode::from(EXIT_FAILED)
        }
    }
}
