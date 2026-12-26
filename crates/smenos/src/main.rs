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
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use supervise::Part;

fn run(part: &str, directory: &str, extra: &[String]) -> Result<(), String> {
    let resolved = resolve_cli_path(directory, "run directory")?;
    let executable =
        std::env::current_exe().map_err(|error| format!("cannot find this program: {error}"))?;
    let mut supervisor = Command::new(executable)
        .arg(SUPERVISE_COMMAND)
        .arg(part)
        .arg(&resolved)
        .args(extra)
        .process_group(0)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start the supervisor: {error}"))?;
    let _open_while_alive = supervisor.stdin.take();
    let status = supervisor
        .wait()
        .map_err(|error| format!("cannot wait for the supervisor: {error}"))?;
    match status.code() {
        Some(0) => Ok(()),
        Some(code) => std::process::exit(code),
        None => Err(format!("the supervisor ended with {status}")),
    }
}

fn run_test_judge(package: &str, flags: &[String]) -> ExitCode {
    let executable = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            eprintln!("smenos: cannot find this program: {error}");
            return ExitCode::from(EXIT_FAILED);
        }
    };
    let mut worker = match Command::new(executable)
        .arg(SUPERVISE_COMMAND)
        .arg(TEST_JUDGE_COMMAND)
        .arg(package)
        .args(flags)
        .process_group(0)
        .stdin(Stdio::piped())
        .spawn()
    {
        Ok(worker) => worker,
        Err(error) => {
            eprintln!("smenos: cannot start test-judge worker: {error}");
            return ExitCode::from(EXIT_FAILED);
        }
    };
    let _open_while_alive = worker.stdin.take();
    match worker.wait() {
        Ok(status) => match status.code() {
            Some(0) => ExitCode::SUCCESS,
            Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(EXIT_FAILED)),
            None => {
                eprintln!("smenos: test-judge worker ended with {status}");
                ExitCode::from(EXIT_FAILED)
            }
        },
        Err(error) => {
            eprintln!("smenos: cannot wait for test-judge worker: {error}");
            ExitCode::from(EXIT_FAILED)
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
    let outcome = match (invoked.as_str(), rest.as_slice()) {
        (SUBMIT_COMMAND, arguments) => spool::submit(arguments),
        (RESULTS_COMMAND, arguments) => spool::results(arguments),
        (_, [flag]) if is_help_flag(flag) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        (_, [flag]) if flag == "-V" || flag == "--version" => {
            println!("smenos {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        (_, [command, arguments @ ..]) if command == AGENT_COMMAND => match arguments {
            [flag] if is_help_flag(flag) => return print_help(AGENT_USAGE),
            [sub, tail @ ..] if sub == RUN_COMMAND => {
                if tail.iter().any(|arg| is_help_flag(arg)) {
                    return print_help(AGENT_USAGE);
                }
                match tail {
                    [session] => {
                        if session.starts_with('-') {
                            return leading_dash_error(session, "<session>", AGENT_USAGE);
                        }
                        let resolved = match resolve_cli_path(session, "session directory") {
                            Ok(path) => path,
                            Err(error) => {
                                eprintln!("agent: {error}");
                                return ExitCode::from(EXIT_FAILED);
                            }
                        };
                        return agent::run_session_cli(&resolved);
                    }
                    _ => return usage_error(AGENT_USAGE),
                }
            }
            _ => return usage_error(AGENT_USAGE),
        },
        (_, [command, arguments @ ..]) if command == AUTH_COMMAND => match arguments {
            [flag] if is_help_flag(flag) => return print_help(AUTH_USAGE),
            [sub, tail @ ..] if sub == "login" => {
                if has_help_flag(tail, &["--account", "--client-id", "--auth-base"]) {
                    return print_help(AUTH_LOGIN_USAGE);
                }
                match tail {
                    [provider, flags @ ..] => {
                        if provider.starts_with('-') {
                            return leading_dash_error(provider, "<provider>", AUTH_LOGIN_USAGE);
                        }
                        auth::login(provider, flags)
                    }
                    [] => return usage_error(AUTH_LOGIN_USAGE),
                }
            }
            [sub, tail @ ..] if sub == "list" => {
                if tail.iter().any(|arg| is_help_flag(arg)) {
                    return print_help(AUTH_LIST_USAGE);
                }
                if !tail.is_empty() {
                    return usage_error(AUTH_LIST_USAGE);
                }
                auth::list()
            }
            [sub, tail @ ..] if sub == "remove" => {
                if tail.iter().any(|arg| is_help_flag(arg)) {
                    return print_help(AUTH_REMOVE_USAGE);
                }
                match tail {
                    [account] => {
                        if account.starts_with('-') {
                            return leading_dash_error(account, "<account>", AUTH_REMOVE_USAGE);
                        }
                        auth::remove(account)
                    }
                    _ => return usage_error(AUTH_REMOVE_USAGE),
                }
            }
            _ => return usage_error(AUTH_USAGE),
        },
        (_, [command, arguments @ ..]) if command == INIT_PACKAGE_COMMAND => {
            if has_help_flag(arguments, &["--objective"]) {
                return print_help(INIT_PACKAGE_USAGE);
            }
            match arguments {
                [directory, flags @ ..] => {
                    if directory.starts_with('-') {
                        return leading_dash_error(directory, "<dir>", INIT_PACKAGE_USAGE);
                    }
                    scaffold::init_package(directory, flags)
                }
                [] => return usage_error(INIT_PACKAGE_USAGE),
            }
        }
        (_, [command, arguments @ ..]) if command == INIT_COMMAND => {
            if has_help_flag(
                arguments,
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
            ) {
                return print_help(INIT_RUN_USAGE);
            }
            match arguments {
                [directory, flags @ ..] => {
                    if directory.starts_with('-') {
                        return leading_dash_error(directory, "<run>", INIT_RUN_USAGE);
                    }
                    scaffold::init_run(directory, flags)
                }
                [] => return usage_error(INIT_RUN_USAGE),
            }
        }
        (_, [command, arguments @ ..]) if command == CHECK_COMMAND => {
            if arguments.iter().any(|arg| is_help_flag(arg)) {
                return print_help(CHECK_USAGE);
            }
            let parsed = match arguments {
                [target, flags @ ..] if !target.starts_with('-') => {
                    Some((target.clone(), flags.to_vec()))
                }
                [first, ..] if first.starts_with('-') => {
                    match extract_positional_with_known_flags(arguments, &["--json"], &[]) {
                        Some(pair) => Some(pair),
                        None => return leading_dash_error(first, "<package-or-run>", CHECK_USAGE),
                    }
                }
                _ => None,
            };
            let Some((target, flags)) = parsed else {
                return usage_error(CHECK_USAGE);
            };
            let wants_json = flags.iter().any(|arg| arg == "--json");
            return match scaffold::check_cli(&target, &flags) {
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
            };
        }
        (_, [command, arguments @ ..]) if command == RUN_COMMAND || command == CONTINUE_COMMAND => {
            let usage = if command == RUN_COMMAND {
                RUN_USAGE
            } else {
                CONTINUE_USAGE
            };
            if arguments.iter().any(|arg| is_help_flag(arg)) {
                return print_help(usage);
            }
            match arguments {
                [directory] => {
                    if directory.starts_with('-') {
                        return leading_dash_error(directory, "<run>", usage);
                    }
                    run(command, directory, &[])
                }
                _ => return usage_error(usage),
            }
        }
        (_, [command, arguments @ ..]) if command == DRAIN_COMMAND => {
            if has_help_flag(arguments, &["--max-submissions"]) {
                return print_help(DRAIN_USAGE);
            }
            match arguments {
                [directory, flags @ ..] => {
                    if directory.starts_with('-') {
                        return leading_dash_error(directory, "<run>", DRAIN_USAGE);
                    }
                    supervise::parse_drain_args(flags).and_then(|max_submissions| {
                        let extra: Vec<String> = match max_submissions {
                            Some(limit) => vec!["--max-submissions".to_owned(), limit.to_string()],
                            None => Vec::new(),
                        };
                        run(DRAIN_COMMAND, directory, &extra)
                    })
                }
                [] => return usage_error(DRAIN_USAGE),
            }
        }
        (_, [command, arguments @ ..]) if command == STOP_COMMAND => {
            if arguments.iter().any(|arg| is_help_flag(arg)) {
                return print_help(STOP_USAGE);
            }
            match arguments {
                [directory, flags @ ..] => {
                    if directory.starts_with('-') {
                        return leading_dash_error(directory, "<run>", STOP_USAGE);
                    }
                    supervise::stop(directory, flags)
                }
                [] => return usage_error(STOP_USAGE),
            }
        }
        (_, [command, part, directory]) if command == SUPERVISE_COMMAND && part == RUN_COMMAND => {
            supervise::run(Path::new(directory), Part::First)
        }
        (_, [command, part, directory])
            if command == SUPERVISE_COMMAND && part == CONTINUE_COMMAND =>
        {
            supervise::run(Path::new(directory), Part::Next)
        }
        (_, [command, part, directory, arguments @ ..])
            if command == SUPERVISE_COMMAND && part == DRAIN_COMMAND =>
        {
            supervise::parse_drain_args(arguments).and_then(|max_submissions| {
                supervise::run(Path::new(directory), Part::Drain { max_submissions })
            })
        }
        (_, [command, part, package, flags @ ..])
            if command == SUPERVISE_COMMAND && part == TEST_JUDGE_COMMAND =>
        {
            return match judge::test_judge_cli(package, flags) {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => ExitCode::from(EXIT_FAILED),
                Err(error) => {
                    eprintln!("smenos: {error}");
                    ExitCode::from(EXIT_FAILED)
                }
            };
        }
        (_, [command, arguments @ ..]) if command == REPLACE_COMMAND => {
            if has_help_flag(
                arguments,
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
            ) {
                return print_help(REPLACE_USAGE);
            }
            match arguments {
                [directory, agent, flags @ ..] => {
                    if directory.starts_with('-') {
                        return leading_dash_error(directory, "<run>", REPLACE_USAGE);
                    }
                    if agent.starts_with('-') {
                        return leading_dash_error(agent, "<agent>", REPLACE_USAGE);
                    }
                    supervise::replace(Path::new(directory), agent, flags)
                }
                [directory] if directory.starts_with('-') => {
                    return leading_dash_error(directory, "<run>", REPLACE_USAGE);
                }
                _ => return usage_error(REPLACE_USAGE),
            }
        }
        (_, [command, arguments @ ..]) if command == MODIFY_COMMAND => {
            if has_help_flag(
                arguments,
                &[
                    "--name",
                    "--brief",
                    "--model",
                    "--reasoning-effort",
                    "--prices",
                    "--message",
                ],
            ) {
                return print_help(MODIFY_USAGE);
            }
            match arguments {
                [directory, agent, flags @ ..] => {
                    if directory.starts_with('-') {
                        return leading_dash_error(directory, "<run>", MODIFY_USAGE);
                    }
                    if agent.starts_with('-') {
                        return leading_dash_error(agent, "<agent>", MODIFY_USAGE);
                    }
                    supervise::modify(Path::new(directory), agent, flags)
                }
                [directory] if directory.starts_with('-') => {
                    return leading_dash_error(directory, "<run>", MODIFY_USAGE);
                }
                _ => return usage_error(MODIFY_USAGE),
            }
        }
        (_, [command, arguments @ ..]) if command == EXTEND_COMMAND => {
            if has_help_flag(
                arguments,
                &[
                    "--add-minutes",
                    "--budget-dollars",
                    "--judge-budget-dollars",
                    "--leg-dollars",
                    "--stall-dollars",
                ],
            ) {
                return print_help(EXTEND_USAGE);
            }
            match arguments {
                [directory, flags @ ..] => {
                    if directory.starts_with('-') {
                        return leading_dash_error(directory, "<run>", EXTEND_USAGE);
                    }
                    supervise::extend(Path::new(directory), flags)
                }
                [] => return usage_error(EXTEND_USAGE),
            }
        }
        (_, [command, arguments @ ..]) if command == STATUS_COMMAND => {
            if arguments.iter().any(|arg| is_help_flag(arg)) {
                return print_help(STATUS_USAGE);
            }
            match arguments {
                [directory, flags @ ..] if !directory.starts_with('-') => {
                    status::print_cli(directory, flags)
                }
                [first, ..] if first.starts_with('-') => {
                    match extract_positional_with_known_flags(arguments, &["--json"], &[]) {
                        Some((directory, flags)) => status::print_cli(&directory, &flags),
                        None => return leading_dash_error(first, "<run>", STATUS_USAGE),
                    }
                }
                _ => return usage_error(STATUS_USAGE),
            }
        }
        (_, [command, arguments @ ..]) if command == RESULTS_COMMAND => {
            if has_help_flag(arguments, &["--id"]) {
                return print_help(RESULTS_USAGE);
            }
            match arguments {
                [directory, flags @ ..] if !directory.starts_with('-') => {
                    results::print_cli(directory, flags)
                }
                [first, ..] if first.starts_with('-') => {
                    match extract_positional_with_known_flags(
                        arguments,
                        &["--valid", "--invalid", "--json"],
                        &["--id"],
                    ) {
                        Some((directory, flags)) => results::print_cli(&directory, &flags),
                        None => return leading_dash_error(first, "<run>", RESULTS_USAGE),
                    }
                }
                _ => return usage_error(RESULTS_USAGE),
            }
        }
        (_, [command, arguments @ ..]) if command == TEST_JUDGE_COMMAND => {
            if has_help_flag(
                arguments,
                &["--model", "--api-base", "--baton", "--role", "--expect"],
            ) {
                return print_help(TEST_JUDGE_USAGE);
            }
            match arguments {
                [package, flags @ ..] => {
                    if package.starts_with('-') {
                        return leading_dash_error(package, "<package>", TEST_JUDGE_USAGE);
                    }
                    return run_test_judge(package, flags);
                }
                [] => return usage_error(TEST_JUDGE_USAGE),
            }
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("smenos: {error}");
            ExitCode::from(EXIT_FAILED)
        }
    }
}
