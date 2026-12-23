mod auth;
mod bash;
mod model;
mod proxy;
mod session;

use model::{Failure, Target, ToolArguments, ToolCall};
use serde::Deserialize;
use serde_json::json;
use session::{Session, Stop};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

const EXIT_FAILED: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_USAGE_LIMIT: u8 = 3;
const EXIT_LOCKED: u8 = 4;
const RESULT_FILE_NAME: &str = "result.md";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArguments {
    command: String,
    timeout_seconds: Option<u64>,
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [command, directory] = arguments.as_slice() else {
        eprintln!("usage: agent run <session>");
        return ExitCode::from(EXIT_USAGE);
    };
    if command != "run" {
        eprintln!("usage: agent run <session>");
        return ExitCode::from(EXIT_USAGE);
    }
    let mut session = match Session::open(Path::new(directory)) {
        Ok(session) => session,
        Err(stop) => return stop_report(&stop),
    };
    let outcome = run(&mut session);
    let reason = match &outcome {
        Ok(()) => json!({ "event": "end", "reason": "reply" }),
        Err(Stop::UsageLimit(message)) => {
            json!({ "event": "end", "reason": "usage_limit", "message": message })
        }
        Err(Stop::Rejected(error)) => {
            json!({ "event": "end", "reason": "rejected", "error": error })
        }
        Err(Stop::Locked) => unreachable!("the session lock is taken before the run starts"),
        Err(Stop::Failed(error)) => json!({ "event": "end", "reason": "failed", "error": error }),
    };
    let journaled = session.journal(reason);
    match outcome.and(journaled) {
        Ok(()) => ExitCode::SUCCESS,
        Err(stop) => stop_report(&stop),
    }
}

fn stop_report(stop: &Stop) -> ExitCode {
    match stop {
        Stop::UsageLimit(message) => {
            eprintln!(
                "agent: the subscription's usage limit is reached: {}",
                json!(message)
            );
            ExitCode::from(EXIT_USAGE_LIMIT)
        }
        Stop::Locked => {
            eprintln!("agent: another process runs this session");
            ExitCode::from(EXIT_LOCKED)
        }
        Stop::Rejected(error) | Stop::Failed(error) => {
            eprintln!("agent: {error}");
            ExitCode::from(EXIT_FAILED)
        }
    }
}

fn run(session: &mut Session) -> Result<(), Stop> {
    let mut http_config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false);
    let http = match &session.config.proxy_socket {
        Some(socket) => {
            http_config = http_config.proxy(None);
            proxy::agent(http_config.build(), socket).map_err(Stop::Failed)?
        }
        None => ureq::Agent::new_with_config(http_config.build()),
    };
    session.resume()?;
    let mut refusals = 0;
    let mut empty_replies = 0;
    loop {
        session.inbox_deliver()?;
        let reply = model_call(session, &http, &mut refusals)?;
        session.reply_accept(&reply)?;
        let tool_calls = model::tool_calls(session.config.provider, &reply.items);
        let calls = tool_calls.len();
        for (index, call) in tool_calls.iter().enumerate() {
            let output = tool_call(session, call, index + 1)?;
            let message = session.tool_output_message(&call.id, &output);
            session.append(vec![message])?;
        }
        let text = model::reply_text(session.config.provider, &reply.items);
        let empty = calls == 0 && text.trim().is_empty();
        assert!(
            !empty || reply.items.is_empty(),
            "an empty reply must not keep transcript items"
        );
        if let Some(details) = &reply.incomplete {
            let message =
                session.user_message(&format!("[agent] the model's reply was cut off: {details}"));
            session.append(vec![message])?;
        } else if empty {
            let message = session.user_message(
                "[agent] the model's reply had no text or tool call; continue with a command or a reply",
            );
            session.append(vec![message])?;
        }
        session.overflow(&reply.usage)?;
        if empty {
            if empty_replies == session.config.retries {
                return Err(Stop::Failed(match &reply.incomplete {
                    Some(details) => format!(
                        "gave up after {empty_replies} retries: the model's reply was cut off with no text or tool call: {details}"
                    ),
                    None => format!(
                        "gave up after {empty_replies} retries: the model's reply had no text or tool call"
                    ),
                }));
            }
            empty_replies += 1;
            std::thread::sleep(Duration::from_secs(session.config.retry_wait_seconds));
            continue;
        }
        empty_replies = 0;
        if calls == 0 && reply.incomplete.is_none() {
            return session.file_write(RESULT_FILE_NAME, text.as_bytes());
        }
    }
}

fn model_call(
    session: &mut Session,
    http: &ureq::Agent,
    refusals: &mut u64,
) -> Result<model::Reply, Stop> {
    let mut tries = 0;
    let mut retries = 0;
    loop {
        let attempt = if session.config.proxy_socket.is_some() {
            model::call(
                http,
                session,
                Target::Proxy {
                    base_url: proxy::BASE_URL,
                },
            )
        } else {
            let Some(auth_file) = &session.config.auth_file else {
                unreachable!("auth_file was validated when proxy_socket is unset");
            };
            auth::token(http, &session.config, auth_file)
                .and_then(|token| model::call(http, session, Target::Direct { token: &token }))
        };
        let failure = match attempt {
            Ok(reply) => return Ok(reply),
            Err(failure) => failure,
        };
        let reason = match failure {
            Failure::UsageLimit(message) => return Err(Stop::UsageLimit(message)),
            Failure::Fatal(error) => return Err(Stop::Failed(error)),
            Failure::Rejected(error) => {
                if session.is_fresh() {
                    return Err(Stop::Rejected(format!(
                        "the model API rejected the request: {error}"
                    )));
                }
                if *refusals >= session.config.refusals_max {
                    if session.config.refusals_max > 0 {
                        session.reset_after_rejection(&error)?;
                    }
                    return Err(Stop::Failed(format!(
                        "gave up after {} refused transcripts: {error}",
                        session.config.refusals_max
                    )));
                }
                *refusals += 1;
                session.rejected(&error)?;
                continue;
            }
            Failure::Connection(reason) => reason,
            Failure::Retry(reason) => {
                if retries == session.config.retries {
                    return Err(Stop::Failed(format!(
                        "gave up after {retries} retries: {reason}"
                    )));
                }
                retries += 1;
                reason
            }
        };
        tries += 1;
        session.journal(json!({ "event": "retry", "retry": tries, "reason": reason }))?;
        std::thread::sleep(Duration::from_secs(session.config.retry_wait_seconds));
    }
}

fn tool_call(session: &mut Session, call: &ToolCall, index: usize) -> Result<String, Stop> {
    if call.name != "bash" {
        return Ok(format!(
            "[agent] there is no tool \"{}\"; the only tool is bash",
            call.name
        ));
    }
    let arguments: Result<BashArguments, serde_json::Error> = match &call.arguments {
        ToolArguments::JsonString(raw) => serde_json::from_str(raw),
        ToolArguments::JsonValue(value) => serde_json::from_value(value.clone()),
    };
    let arguments = match arguments {
        Ok(arguments) => arguments,
        Err(error) => {
            return Ok(format!(
                "[agent] the arguments were not accepted: {error}; send an object with `command` (string) and optionally `timeout_seconds` (integer)"
            ));
        }
    };
    if arguments.command.contains('\0') {
        return Ok("[agent] the command contains a NUL byte; remove it and try again".to_owned());
    }
    let timeout = match arguments.timeout_seconds {
        Some(seconds) if seconds == 0 || seconds > session.config.bash_timeout_seconds_max => {
            return Ok(format!(
                "[agent] timeout_seconds is {seconds}; give an integer from 1 to {}",
                session.config.bash_timeout_seconds_max
            ));
        }
        Some(seconds) => seconds,
        None => session.config.bash_timeout_seconds,
    };
    let outcome = bash::run(
        &arguments.command,
        &session.config.workdir,
        session.directory(),
        Duration::from_secs(timeout),
        &session.output_path(),
        session.config.bash_output_bytes_max,
        &session.kept_output_path(index),
    )
    .map_err(Stop::Failed)?;
    session.journal(json!({
        "event": "tool",
        "command": arguments.command,
        "exit": outcome.exit,
        "killed": outcome.killed,
        "seconds": outcome.seconds,
    }))?;
    Ok(outcome.text)
}
