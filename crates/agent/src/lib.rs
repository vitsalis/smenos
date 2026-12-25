pub mod auth;
mod bash;
pub mod model;
mod proxy;
mod session;

pub use bash::kill_process_group;
use model::{Failure, RetryKind, Target, ToolArguments, ToolCall};
use serde::Deserialize;
use serde_json::json;
pub use session::{
    EndReason, JournalEvent, JournalRecord, Provider, RejectAction, TraceTurn, file_write_atomic,
    tool_output_message, unix_seconds, user_message,
};
use session::{Session, Stop};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

const EXIT_FAILED: u8 = 1;
const EXIT_USAGE_LIMIT: u8 = 3;
const EXIT_LOCKED: u8 = 4;
const RESULT_FILE_NAME: &str = "result.md";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BashArguments {
    command: String,
    timeout_seconds: Option<u64>,
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn collapse_single_line(text: &str) -> String {
    if !text.contains(['\n', '\r']) {
        return text.trim().to_owned();
    }
    text.split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn execute_session(directory: &Path) -> Result<(), Stop> {
    let mut session = Session::open(directory)?;
    let outcome = run(&mut session);
    let end_event = match &outcome {
        Ok(()) => JournalEvent::End {
            reason: EndReason::Reply,
            message: None,
            error: None,
            fatal: false,
        },
        Err(Stop::UsageLimit(message)) => JournalEvent::End {
            reason: EndReason::UsageLimit,
            message: Some(message.clone()),
            error: None,
            fatal: false,
        },
        Err(Stop::Rejected(error)) => JournalEvent::End {
            reason: EndReason::Rejected,
            message: None,
            error: Some(collapse_single_line(error)),
            fatal: false,
        },
        Err(Stop::Locked) => unreachable!("the session lock is taken before the run starts"),
        Err(Stop::Failed(error)) => JournalEvent::End {
            reason: EndReason::Failed,
            message: None,
            error: Some(collapse_single_line(error)),
            fatal: false,
        },
        Err(Stop::Fatal(error)) => JournalEvent::End {
            reason: EndReason::Failed,
            message: None,
            error: Some(collapse_single_line(error)),
            fatal: true,
        },
    };
    let journaled = session.journal(end_event);
    outcome.and(journaled)
}

fn stop_message(stop: &Stop) -> String {
    match stop {
        Stop::UsageLimit(message) => {
            format!(
                "the subscription's usage limit is reached: {}",
                json!(message)
            )
        }
        Stop::Locked => "another process runs this session".to_owned(),
        Stop::Rejected(error) | Stop::Failed(error) | Stop::Fatal(error) => {
            collapse_single_line(error)
        }
    }
}

fn stop_report(stop: &Stop) -> ExitCode {
    eprintln!("agent: {}", stop_message(stop));
    match stop {
        Stop::UsageLimit(_) => ExitCode::from(EXIT_USAGE_LIMIT),
        Stop::Locked => ExitCode::from(EXIT_LOCKED),
        Stop::Rejected(_) | Stop::Failed(_) | Stop::Fatal(_) => ExitCode::from(EXIT_FAILED),
    }
}

pub fn run_session_cli(directory: &Path) -> ExitCode {
    match execute_session(directory) {
        Ok(()) => ExitCode::SUCCESS,
        Err(stop) => stop_report(&stop),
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
        let (reason, wait_seconds) = match failure {
            Failure::UsageLimit(message) => return Err(Stop::UsageLimit(message)),
            Failure::Fatal(error) => return Err(Stop::Fatal(error)),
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
            Failure::Connection(reason) => (reason, session.config.retry_wait_seconds),
            Failure::Retry(retry) => {
                if let Some(usage) = retry.usage {
                    session.usage_record(usage, retry.seconds)?;
                }
                if retry.kind == RetryKind::Refused && !session.is_fresh() {
                    if *refusals >= session.config.refusals_max {
                        if session.config.refusals_max > 0 {
                            session.reset_after_rejection(&retry.reason)?;
                        }
                        return Err(Stop::Failed(format!(
                            "gave up after {} refused transcripts: {}",
                            session.config.refusals_max, retry.reason
                        )));
                    }
                    *refusals += 1;
                    session.rejected(&retry.reason)?;
                    continue;
                }
                if retries == session.config.retries {
                    return Err(Stop::Failed(format!(
                        "gave up after {retries} retries: {}",
                        retry.reason
                    )));
                }
                retries += 1;
                let hinted = retry.retry_after_seconds.map_or(0, |seconds| {
                    seconds.min(session.config.model_call_seconds_max)
                });
                (retry.reason, session.config.retry_wait_seconds.max(hinted))
            }
        };
        tries += 1;
        session.journal(JournalEvent::Retry {
            retry: tries,
            reason,
        })?;
        std::thread::sleep(Duration::from_secs(wait_seconds));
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
    session.journal(JournalEvent::Tool {
        command: arguments.command,
        exit: outcome.exit,
        killed: outcome.killed,
        seconds: outcome.seconds,
    })?;
    Ok(outcome.text)
}
