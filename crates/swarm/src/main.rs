mod config;
mod fs_safe;
mod judge;
mod proxy;
mod referee;
mod results;
mod sandbox;
mod snapshot;
mod spend;
mod spool;
mod status;
mod supervise;

use config::{RESULTS_COMMAND, RETRACT_COMMAND, SUBMIT_COMMAND};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use supervise::Part;

const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;
const SUPERVISE_COMMAND: &str = "supervise";
const RUN_COMMAND: &str = "run";
const CONTINUE_COMMAND: &str = "continue";
const DRAIN_COMMAND: &str = "drain";
const EXTEND_COMMAND: &str = "extend";
const REPLACE_COMMAND: &str = "replace";
const MODIFY_COMMAND: &str = "modify";
const USAGE: &str = "usage: swarm run <run>\n       swarm continue <run>\n       swarm drain <run> [--max-submissions <n>]\n       swarm extend <run> [--add-minutes <minutes>] [--budget-dollars <dollars>] [--judge-concurrency <n>]\n       swarm replace <run> <agent> [--brief <file> | --no-brief] [--role <name>] [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] [--message <text>]\n       swarm modify <run> <agent> [--brief <file> | --no-brief] [--role <name>] [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] [--message <text>] [--restart]\n       swarm status <run>\n       swarm submit [--replaces <n>]... <file>...\n       swarm retract <n>\n       swarm results";

fn run(part: &str, directory: &str, extra: &[String]) -> Result<(), String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("cannot find this program: {error}"))?;
    let mut supervisor = Command::new(executable)
        .args([SUPERVISE_COMMAND, part, directory])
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
        (_, [command, directory]) if command == "status" => status::print(Path::new(directory)),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("swarm: {error}");
            ExitCode::from(EXIT_FAILED)
        }
    }
}
