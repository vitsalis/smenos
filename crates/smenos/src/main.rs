mod auth;
mod config;
mod fs_safe;
mod judge;
mod proxy;
mod referee;
mod results;
mod sandbox;
mod scaffold;
mod snapshot;
mod spend;
mod spool;
mod status;
mod supervise;

use config::{RESULTS_COMMAND, RETRACT_COMMAND, SUBMIT_COMMAND, resolve_cli_path};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use supervise::Part;

const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;
const SUPERVISE_COMMAND: &str = "supervise";
const AGENT_COMMAND: &str = "agent";
const AUTH_COMMAND: &str = "auth";
const INIT_PACKAGE_COMMAND: &str = "init-package";
const INIT_COMMAND: &str = "init";
const RUN_COMMAND: &str = "run";
const CONTINUE_COMMAND: &str = "continue";
const DRAIN_COMMAND: &str = "drain";
const STOP_COMMAND: &str = "stop";
const EXTEND_COMMAND: &str = "extend";
const REPLACE_COMMAND: &str = "replace";
const MODIFY_COMMAND: &str = "modify";
const STATUS_COMMAND: &str = "status";
const USAGE: &str = "usage: smenos init-package <dir> [--objective <single-direction|pareto-frontier|catalog>]\n       smenos init <run> --package <dir> [--provider <openai-responses|anthropic|openrouter>] [--model <model>] [--account <name>] [--agents <n>] [--minutes <min>] [--budget-dollars <usd>] [--prices <in,cached,out>]\n       smenos auth login <openai|openai-responses|anthropic|openrouter> [--account <name>] [--chatgpt --client-id <id> [--auth-base <url>]]\n       smenos auth list\n       smenos auth remove <account>\n       smenos run <run>\n       smenos continue <run>\n       smenos drain <run> [--max-submissions <n>]\n       smenos stop <run>\n       smenos extend <run> [--add-minutes <minutes>] [--budget-dollars <dollars>] [--judge-concurrency <n>]\n       smenos replace <run> <agent> [--brief <file> | --no-brief] [--role <name>] [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] [--account <name>] [--message <text>]\n       smenos modify <run> <agent> [--brief <file> | --no-brief] [--role <name>] [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] [--message <text>] [--restart]\n       smenos status <run> [--json]\n       smenos agent run <session>\n       smenos submit [--replaces <n>]... <file>...\n       smenos retract <n>\n       smenos results";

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

fn main() -> ExitCode {
    let mut arguments = std::env::args();
    let invoked = arguments.next().unwrap_or_default();
    let invoked = Path::new(&invoked)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let rest: Vec<String> = arguments.collect();
    let outcome = match (invoked.as_str(), rest.as_slice()) {
        (SUBMIT_COMMAND, arguments) => spool::submit(arguments),
        (RETRACT_COMMAND, arguments) => spool::retract(arguments),
        (RESULTS_COMMAND, arguments) => spool::results(arguments),
        (_, [command, arguments @ ..]) if command == AGENT_COMMAND => match arguments {
            [sub, session] if sub == RUN_COMMAND => {
                let resolved = match resolve_cli_path(session, "session directory") {
                    Ok(path) => path,
                    Err(error) => {
                        eprintln!("agent: {error}");
                        return ExitCode::from(EXIT_FAILED);
                    }
                };
                return agent::run_session_cli(&resolved);
            }
            _ => {
                eprintln!("usage: agent run <session>");
                return ExitCode::from(EXIT_USAGE);
            }
        },
        (_, [command, sub, provider, arguments @ ..])
            if command == AUTH_COMMAND && sub == "login" =>
        {
            auth::login(provider, arguments)
        }
        (_, [command, sub]) if command == AUTH_COMMAND && sub == "list" => auth::list(),
        (_, [command, sub, account]) if command == AUTH_COMMAND && sub == "remove" => {
            auth::remove(account)
        }
        (_, [command, directory, arguments @ ..]) if command == INIT_PACKAGE_COMMAND => {
            scaffold::init_package(directory, arguments)
        }
        (_, [command, directory, arguments @ ..]) if command == INIT_COMMAND => {
            scaffold::init_run(directory, arguments)
        }
        (_, [command, arguments @ ..]) if command == SUBMIT_COMMAND => spool::submit(arguments),
        (_, [command, arguments @ ..]) if command == RETRACT_COMMAND => spool::retract(arguments),
        (_, [command, arguments @ ..]) if command == RESULTS_COMMAND => spool::results(arguments),
        (_, [command, directory]) if command == RUN_COMMAND || command == CONTINUE_COMMAND => {
            run(command, directory, &[])
        }
        (_, [command, directory, arguments @ ..]) if command == DRAIN_COMMAND => {
            supervise::parse_drain_args(arguments).and_then(|max_submissions| {
                let extra: Vec<String> = match max_submissions {
                    Some(limit) => vec!["--max-submissions".to_owned(), limit.to_string()],
                    None => Vec::new(),
                };
                run(DRAIN_COMMAND, directory, &extra)
            })
        }
        (_, [command, directory, arguments @ ..]) if command == STOP_COMMAND => {
            supervise::stop(directory, arguments)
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
        (_, [command, directory, agent, arguments @ ..]) if command == REPLACE_COMMAND => {
            supervise::replace(Path::new(directory), agent, arguments)
        }
        (_, [command, directory, agent, arguments @ ..]) if command == MODIFY_COMMAND => {
            supervise::modify(Path::new(directory), agent, arguments)
        }
        (_, [command, directory, arguments @ ..]) if command == EXTEND_COMMAND => {
            supervise::extend(Path::new(directory), arguments)
        }
        (_, [command, directory, arguments @ ..]) if command == STATUS_COMMAND => {
            status::print_cli(directory, arguments)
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
