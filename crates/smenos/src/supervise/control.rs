use super::{AGENT_JOURNAL_FILE_NAME, Phase, SECONDS_PER_MINUTE, Supervisor};
use crate::auth::validate_account_name;
use crate::cli::{
    DRAIN_USAGE, EXTEND_USAGE, MODIFY_USAGE, REPLACE_USAGE, STOP_USAGE, parse_positive_f64,
    parse_positive_usize, parse_prices_flag, parse_provider_flag, split_flag, take_flag_value,
};
use crate::config::{
    CONFIG_FILE_NAME, Config, JOURNAL_FILE_NAME, Prices, Provider, resolve_cli_path,
};
use crate::events::{RunEvent, events, part_last, since_epoch};
use crate::judge::POLL_PAUSE;
use crate::session_dir::{
    SessionLegMarker, begin_disk_leg_retirement, bind_control_listener, connect_control_stream,
    finish_disk_leg_retirement, open_journal_append, open_run_dir_for_lock, read_session_leg,
    remove_control_socket_file, reset_agent_spool_directory, session_directory,
    session_entry_exists, sweep_run_quarantines,
};
use crate::spend::{AgentJournal, agent_spend_state};
use serde::{Deserialize, Serialize};
use std::fs::{File, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::num::NonZeroUsize;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const CONTROL_SERVER_IO_TIMEOUT: Duration = Duration::from_millis(500);
const CONTROL_CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_REQUEST_BYTES_MAX: usize = 65536;
const CONTROL_RESPONSE_BYTES_MAX: usize = 16384;

pub(super) enum BriefUpdate {
    Set(PathBuf),
    Clear,
}

impl BriefUpdate {
    fn from_wire(brief: Option<PathBuf>, no_brief: bool) -> Result<Option<Self>, String> {
        match (brief, no_brief) {
            (Some(_), true) => Err(
                "cannot combine --brief and --no-brief; pass --brief <file> to set a brief or --no-brief to clear it"
                    .to_owned(),
            ),
            (Some(path), false) => Ok(Some(Self::Set(path))),
            (None, true) => Ok(Some(Self::Clear)),
            (None, false) => Ok(None),
        }
    }

    fn into_wire(update: Option<Self>) -> (Option<PathBuf>, bool) {
        match update {
            Some(Self::Set(path)) => (Some(path), false),
            Some(Self::Clear) => (None, true),
            None => (None, false),
        }
    }
}

pub(super) enum ResolvedBriefUpdate {
    Set { path: PathBuf, text: String },
    Clear,
}

pub(super) struct ResolvedAuthUpdate {
    pub(super) provider: Provider,
    pub(super) account: String,
    pub(super) api_base: String,
    pub(super) max_output_tokens: Option<u64>,
    pub(super) context_window_tokens: u64,
    pub(super) auth_file: PathBuf,
    pub(super) switched_provider: bool,
}

pub(super) struct LiveAgentUpdate {
    pub(super) agent: u32,
    pub(super) name: Option<String>,
    pub(super) brief: Option<BriefUpdate>,
    pub(super) provider: Option<Provider>,
    pub(super) model: Option<String>,
    pub(super) reasoning_effort: Option<String>,
    pub(super) prices: Option<Prices>,
    pub(super) account: Option<String>,
    pub(super) message: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ControlRequest {
    Stop,
    Extend {
        #[serde(default)]
        add_minutes: Option<f64>,
        #[serde(default)]
        budget_dollars: Option<f64>,
        #[serde(default)]
        judge_budget_dollars: Option<f64>,
        #[serde(default)]
        leg_dollars: Option<f64>,
        #[serde(default)]
        stall_dollars: Option<f64>,
    },
    Replace {
        agent: u32,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        brief: Option<PathBuf>,
        #[serde(default)]
        no_brief: bool,
        #[serde(default)]
        provider: Option<Provider>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        reasoning_effort: Option<String>,
        #[serde(default)]
        prices: Option<Prices>,
        #[serde(default)]
        account: Option<String>,
        #[serde(default)]
        message: Option<String>,
    },
    Modify {
        agent: u32,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        brief: Option<PathBuf>,
        #[serde(default)]
        no_brief: bool,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        reasoning_effort: Option<String>,
        #[serde(default)]
        prices: Option<Prices>,
        #[serde(default)]
        message: Option<String>,
        #[serde(default)]
        restart: bool,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ControlReply {
    Stopped,
    Ok {
        ends_at: u64,
        remaining_minutes: f64,
        part_minutes: f64,
        budget_dollars: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        judge_budget_dollars: Option<f64>,
    },
    AgentReplaced {
        agent: u32,
        name: Option<String>,
        provider: Provider,
        model: String,
        prices: Prices,
    },
    AgentModified {
        agent: u32,
        name: Option<String>,
        model: String,
        prices: Prices,
        task_changed: bool,
        restarted: bool,
    },
    Error {
        error: String,
    },
}

pub(super) struct ControlSocket {
    listener: UnixListener,
    path: PathBuf,
}

impl ControlSocket {
    pub(super) fn bind(run: &Path, run_dir: &File) -> Result<Self, String> {
        let (listener, path) = bind_control_listener(run, run_dir)?;
        Ok(Self { listener, path })
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        remove_control_socket_file(&self.path);
    }
}

fn control_read_line_capped(
    stream: &mut UnixStream,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + timeout;
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 512];
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err("control message timed out".to_owned());
        };
        if remaining.is_zero() {
            return Err("control message timed out".to_owned());
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut chunk) {
            Ok(0) => {
                if buffer.is_empty() {
                    return Err("empty control message".to_owned());
                }
                return Ok(buffer);
            }
            Ok(count) => {
                let slice = &chunk[..count];
                if let Some(newline) = slice.iter().position(|byte| *byte == b'\n') {
                    if buffer.len() + newline > limit {
                        return Err(format!("control message exceeds {limit} bytes"));
                    }
                    buffer.extend_from_slice(&slice[..newline]);
                    return Ok(buffer);
                }
                if buffer.len() + count > limit {
                    return Err(format!("control message exceeds {limit} bytes"));
                }
                buffer.extend_from_slice(slice);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error)
                if error.kind() == ErrorKind::WouldBlock || error.kind() == ErrorKind::TimedOut =>
            {
                return Err("control message timed out".to_owned());
            }
            Err(error) => return Err(format!("cannot read control message: {error}")),
        }
    }
}

fn control_write_reply(stream: &mut UnixStream, reply: &ControlReply) {
    let Ok(mut line) = serde_json::to_string(reply) else {
        unreachable!("control reply serializes");
    };
    line.push('\n');
    let _ = stream.set_write_timeout(Some(CONTROL_SERVER_IO_TIMEOUT));
    let _ = stream.write_all(line.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

pub(super) fn validate_add_minutes(minutes: f64) -> Result<Duration, String> {
    if !minutes.is_finite() || minutes <= 0.0 {
        return Err(format!(
            "add_minutes is {minutes}; give a finite number of minutes above zero"
        ));
    }
    let duration =
        Duration::try_from_secs_f64(minutes * SECONDS_PER_MINUTE as f64).map_err(|_| {
            format!("add_minutes is {minutes}, which is too large to time; give fewer minutes")
        })?;
    if duration.is_zero() {
        return Err(format!(
            "add_minutes is {minutes}, which is too small to time; give a larger number of minutes"
        ));
    }
    Ok(duration)
}

fn should_reject_non_stop_request(phase: Phase, interrupted: bool) -> bool {
    phase == Phase::Ending || interrupted
}

impl Supervisor {
    fn control_handle(&mut self, mut stream: UnixStream) -> Result<(), String> {
        let _ = stream.set_nonblocking(false);
        let raw = match control_read_line_capped(
            &mut stream,
            CONTROL_REQUEST_BYTES_MAX,
            CONTROL_SERVER_IO_TIMEOUT,
        ) {
            Ok(raw) => raw,
            Err(error) => {
                control_write_reply(&mut stream, &ControlReply::Error { error });
                return Ok(());
            }
        };
        let request: ControlRequest = match serde_json::from_slice(&raw) {
            Ok(request) => request,
            Err(error) => {
                control_write_reply(
                    &mut stream,
                    &ControlReply::Error {
                        error: format!("invalid control request: {error}"),
                    },
                );
                return Ok(());
            }
        };
        if matches!(request, ControlRequest::Stop) {
            let reply = if self.phase == Phase::Ending
                || (self.phase == Phase::DrainingJudges && self.interrupted.load(Ordering::Relaxed))
            {
                ControlReply::Error {
                    error: format!(
                        "run {} is already stopping; queued judge dispatches are paused and it will exit once in-flight judges finish",
                        self.setup.run.display()
                    ),
                }
            } else if self.phase == Phase::DrainingJudges {
                self.interrupted.store(true, Ordering::Relaxed);
                self.phase = Phase::Ending;
                ControlReply::Stopped
            } else {
                self.interrupted.store(true, Ordering::Relaxed);
                ControlReply::Stopped
            };
            control_write_reply(&mut stream, &reply);
            return Ok(());
        }
        if should_reject_non_stop_request(self.phase, self.interrupted.load(Ordering::Relaxed)) {
            control_write_reply(
                &mut stream,
                &ControlReply::Error {
                    error: format!(
                        "run {} is already ending; wait for it to finish, edit {} and run `smenos continue` instead",
                        self.setup.run.display(),
                        self.setup.run.join(CONFIG_FILE_NAME).display()
                    ),
                },
            );
            return Ok(());
        }
        let reply = match request {
            ControlRequest::Stop => unreachable!("stop handled above"),
            ControlRequest::Extend {
                add_minutes,
                budget_dollars,
                judge_budget_dollars,
                leg_dollars,
                stall_dollars,
            } => self.apply_extend(
                add_minutes,
                budget_dollars,
                judge_budget_dollars,
                leg_dollars,
                stall_dollars,
            )?,
            ControlRequest::Replace {
                agent,
                name,
                brief,
                no_brief,
                provider,
                model,
                reasoning_effort,
                prices,
                account,
                message,
            } => match BriefUpdate::from_wire(brief, no_brief) {
                Ok(brief) => self.apply_replace(LiveAgentUpdate {
                    agent,
                    name,
                    brief,
                    provider,
                    model,
                    reasoning_effort,
                    prices,
                    account,
                    message,
                })?,
                Err(error) => ControlReply::Error { error },
            },
            ControlRequest::Modify {
                agent,
                name,
                brief,
                no_brief,
                model,
                reasoning_effort,
                prices,
                message,
                restart,
            } => match BriefUpdate::from_wire(brief, no_brief) {
                Ok(brief) => self.apply_modify(
                    LiveAgentUpdate {
                        agent,
                        name,
                        brief,
                        provider: None,
                        model,
                        reasoning_effort,
                        prices,
                        account: None,
                        message,
                    },
                    restart,
                )?,
                Err(error) => ControlReply::Error { error },
            },
        };
        control_write_reply(&mut stream, &reply);
        Ok(())
    }

    fn control_accept_one(&self) -> Option<UnixStream> {
        let control = self.control.as_ref()?;
        loop {
            match control.listener.accept() {
                Ok((stream, _)) => return Some(stream),
                Err(error) if error.kind() == ErrorKind::WouldBlock => return None,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return None,
            }
        }
    }

    pub(super) fn control_poll(&mut self) -> Result<(), String> {
        if let Some(stream) = self.control_accept_one() {
            self.control_handle(stream)?;
        }
        Ok(())
    }

    pub(super) fn control_drain_ending(&mut self) -> Result<(), String> {
        while let Some(stream) = self.control_accept_one() {
            self.control_handle(stream)?;
        }
        Ok(())
    }
}

pub fn parse_drain_args(arguments: &[String]) -> Result<Option<NonZeroUsize>, String> {
    let mut max_submissions: Option<NonZeroUsize> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!("unexpected argument {arg:?}; use `{DRAIN_USAGE}`"));
        };
        match flag {
            "--max-submissions" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if max_submissions.is_some() {
                    return Err("--max-submissions was given more than once".to_owned());
                }
                max_submissions = Some(parse_positive_usize("--max-submissions", raw)?);
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{DRAIN_USAGE}`"));
            }
        }
    }
    Ok(max_submissions)
}

fn parse_agent_number(agent: &str) -> Result<u32, String> {
    let number: u32 = agent.parse().map_err(|_| {
        format!("{agent:?} is not an agent's number; give one that `smenos status` lists")
    })?;
    if number == 0 {
        return Err(
            "\"0\" is not an agent's number; agent numbers start at 1 (see `smenos status`)"
                .to_owned(),
        );
    }
    Ok(number)
}

fn parse_brief_cli_path(raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("--brief is blank; give a readable UTF-8 brief file".to_owned());
    }
    resolve_cli_path(raw, "--brief")
}

struct AgentUpdateFlags {
    name: Option<String>,
    brief: Option<BriefUpdate>,
    provider: Option<Provider>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    prices: Option<Prices>,
    account: Option<String>,
    message: Option<String>,
    restart: bool,
}

impl AgentUpdateFlags {
    fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.brief.is_none()
            && self.provider.is_none()
            && self.model.is_none()
            && self.reasoning_effort.is_none()
            && self.prices.is_none()
            && self.account.is_none()
            && self.message.is_none()
            && !self.restart
    }
}

fn parse_agent_update_flags(
    arguments: &[String],
    allow_restart: bool,
    allow_account_and_provider: bool,
    usage: &str,
) -> Result<AgentUpdateFlags, String> {
    let mut name: Option<String> = None;
    let mut brief: Option<BriefUpdate> = None;
    let mut provider: Option<Provider> = None;
    let mut model: Option<String> = None;
    let mut reasoning_effort: Option<String> = None;
    let mut prices: Option<Prices> = None;
    let mut account: Option<String> = None;
    let mut message: Option<String> = None;
    let mut restart = false;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!("unexpected argument {arg:?}; use `{usage}`"));
        };
        match flag {
            "--name" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if name.is_some() {
                    return Err("--name was given more than once".to_owned());
                }
                name = Some(raw.to_owned());
            }
            "--brief" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                match &brief {
                    Some(BriefUpdate::Set(_)) => {
                        return Err("--brief was given more than once".to_owned());
                    }
                    Some(BriefUpdate::Clear) => {
                        return Err(
                            "cannot combine --brief and --no-brief; pass --brief <file> to set a brief or --no-brief to clear it"
                                .to_owned(),
                        );
                    }
                    None => {
                        brief = Some(BriefUpdate::Set(parse_brief_cli_path(raw)?));
                    }
                }
            }
            "--no-brief" => {
                if inline.is_some() {
                    return Err("--no-brief does not take a value".to_owned());
                }
                match &brief {
                    Some(BriefUpdate::Clear) => {
                        return Err("--no-brief was given more than once".to_owned());
                    }
                    Some(BriefUpdate::Set(_)) => {
                        return Err(
                            "cannot combine --brief and --no-brief; pass --brief <file> to set a brief or --no-brief to clear it"
                                .to_owned(),
                        );
                    }
                    None => {
                        brief = Some(BriefUpdate::Clear);
                    }
                }
            }
            "--provider" if allow_account_and_provider => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if provider.is_some() {
                    return Err("--provider was given more than once".to_owned());
                }
                provider = Some(parse_provider_flag(raw)?);
            }
            "--model" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if model.is_some() {
                    return Err("--model was given more than once".to_owned());
                }
                model = Some(raw.to_owned());
            }
            "--reasoning-effort" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if reasoning_effort.is_some() {
                    return Err("--reasoning-effort was given more than once".to_owned());
                }
                reasoning_effort = Some(raw.to_owned());
            }
            "--prices" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if prices.is_some() {
                    return Err("--prices was given more than once".to_owned());
                }
                prices = Some(parse_prices_flag(raw)?);
            }
            "--account" if allow_account_and_provider => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if account.is_some() {
                    return Err("--account was given more than once".to_owned());
                }
                validate_account_name(raw)?;
                account = Some(raw.to_owned());
            }
            "--message" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if message.is_some() {
                    return Err("--message was given more than once".to_owned());
                }
                message = Some(raw.to_owned());
            }
            "--restart" if allow_restart => {
                if inline.is_some() {
                    return Err("--restart does not take a value".to_owned());
                }
                if restart {
                    return Err("--restart was given more than once".to_owned());
                }
                restart = true;
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{usage}`"));
            }
        }
    }
    Ok(AgentUpdateFlags {
        name,
        brief,
        provider,
        model,
        reasoning_effort,
        prices,
        account,
        message,
        restart,
    })
}

pub(crate) fn canonicalize_run_cli(run_raw: &str) -> Result<PathBuf, String> {
    let resolved = resolve_cli_path(run_raw, "run directory")?;
    resolved.canonicalize().map_err(|error| {
        format!(
            "cannot use the run directory {}: {error}",
            resolved.display()
        )
    })
}

pub(super) fn canonicalize_run_arg(run: &Path) -> Result<PathBuf, String> {
    let raw = run
        .to_str()
        .ok_or_else(|| format!("run directory {} is not valid UTF-8", run.display()))?;
    canonicalize_run_cli(raw)
}

fn not_active_error(run: &Path) -> String {
    format!(
        "run {} is not active; edit {} and run `smenos continue` instead",
        run.display(),
        run.join(CONFIG_FILE_NAME).display()
    )
}

fn stop_not_active_error(run: &Path) -> String {
    if let Ok(records) = events(run)
        && let Some((_, Some(end_rec))) = part_last(&records)
        && let RunEvent::End { reason, .. } = &end_rec.event
        && !reason.is_empty()
    {
        return format!("run {} has already ended ({reason})", run.display());
    }
    if !run.join(JOURNAL_FILE_NAME).exists() {
        return format!(
            "run {} is not active (it has not started yet)",
            run.display()
        );
    }
    format!("run {} is not active", run.display())
}

enum ControlSendError {
    Inactive,
    Failed(String),
}

fn control_send(run: &Path, request: &ControlRequest) -> Result<ControlReply, String> {
    control_send_with_inactive(run, request, not_active_error)
}

fn control_send_with_inactive(
    run: &Path,
    request: &ControlRequest,
    on_inactive: impl Fn(&Path) -> String,
) -> Result<ControlReply, String> {
    control_send_raw(run, request).map_err(|error| match error {
        ControlSendError::Inactive => on_inactive(run),
        ControlSendError::Failed(message) => message,
    })
}

fn control_send_raw(
    run: &Path,
    request: &ControlRequest,
) -> Result<ControlReply, ControlSendError> {
    let mut stream = match connect_control_stream(run) {
        Ok(Some(stream)) => stream,
        Ok(None) => return Err(ControlSendError::Inactive),
        Err(error) => return Err(ControlSendError::Failed(error)),
    };
    stream
        .set_read_timeout(Some(CONTROL_CLIENT_IO_TIMEOUT))
        .map_err(|error| {
            ControlSendError::Failed(format!("cannot set control read timeout: {error}"))
        })?;
    stream
        .set_write_timeout(Some(CONTROL_CLIENT_IO_TIMEOUT))
        .map_err(|error| {
            ControlSendError::Failed(format!("cannot set control write timeout: {error}"))
        })?;
    let Ok(mut payload) = serde_json::to_string(request) else {
        unreachable!("control request serializes");
    };
    if payload.len() > CONTROL_REQUEST_BYTES_MAX {
        return Err(ControlSendError::Failed(format!(
            "control request exceeds {CONTROL_REQUEST_BYTES_MAX} bytes; shorten --message or other arguments"
        )));
    }
    payload.push('\n');
    stream
        .write_all(payload.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|error| {
            ControlSendError::Failed(format!("cannot send control request: {error}"))
        })?;
    let reply_bytes = control_read_line_capped(
        &mut stream,
        CONTROL_RESPONSE_BYTES_MAX,
        CONTROL_CLIENT_IO_TIMEOUT,
    )
    .map_err(ControlSendError::Failed)?;
    serde_json::from_slice(&reply_bytes).map_err(|error| {
        ControlSendError::Failed(format!("invalid control reply from supervisor: {error}"))
    })
}

pub fn stop(run_raw: &str, arguments: &[String]) -> Result<(), String> {
    if let Some(extra) = arguments.first() {
        return Err(format!("unexpected argument {extra:?}; use `{STOP_USAGE}`"));
    }
    let run = canonicalize_run_cli(run_raw)?;
    match control_send_with_inactive(&run, &ControlRequest::Stop, stop_not_active_error)? {
        ControlReply::Stopped => {
            println!("smenos: stopping run {}", run.display());
            Ok(())
        }
        ControlReply::Error { error } => Err(error),
        _ => Err("unexpected control reply from supervisor".to_owned()),
    }
}

pub fn extend(run: &Path, arguments: &[String]) -> Result<(), String> {
    let mut add_minutes: Option<f64> = None;
    let mut budget_dollars: Option<f64> = None;
    let mut judge_budget_dollars: Option<f64> = None;
    let mut leg_dollars: Option<f64> = None;
    let mut stall_dollars: Option<f64> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!("unexpected argument {arg:?}; use `{EXTEND_USAGE}`"));
        };
        match flag {
            "--add-minutes" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if add_minutes.is_some() {
                    return Err("--add-minutes was given more than once".to_owned());
                }
                let value = parse_positive_f64("--add-minutes", raw)?;
                let delta = validate_add_minutes(value)?;
                if Instant::now().checked_add(delta).is_none()
                    || since_epoch().checked_add(delta).is_none()
                {
                    return Err(format!(
                        "--add-minutes is {value}, which is too large to time; give fewer minutes"
                    ));
                }
                add_minutes = Some(value);
            }
            "--budget-dollars" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if budget_dollars.is_some() {
                    return Err("--budget-dollars was given more than once".to_owned());
                }
                budget_dollars = Some(parse_positive_f64("--budget-dollars", raw)?);
            }
            "--judge-budget-dollars" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if judge_budget_dollars.is_some() {
                    return Err("--judge-budget-dollars was given more than once".to_owned());
                }
                judge_budget_dollars = Some(parse_positive_f64("--judge-budget-dollars", raw)?);
            }
            "--leg-dollars" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if leg_dollars.is_some() {
                    return Err("--leg-dollars was given more than once".to_owned());
                }
                leg_dollars = Some(parse_positive_f64("--leg-dollars", raw)?);
            }
            "--stall-dollars" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if stall_dollars.is_some() {
                    return Err("--stall-dollars was given more than once".to_owned());
                }
                stall_dollars = Some(parse_positive_f64("--stall-dollars", raw)?);
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{EXTEND_USAGE}`"));
            }
        }
    }
    if add_minutes.is_none()
        && budget_dollars.is_none()
        && judge_budget_dollars.is_none()
        && leg_dollars.is_none()
        && stall_dollars.is_none()
    {
        return Err(format!(
            "give at least one of --add-minutes <minutes>, --budget-dollars <dollars>, --judge-budget-dollars <dollars>, --leg-dollars <dollars> or --stall-dollars <dollars>; use `{EXTEND_USAGE}`"
        ));
    }
    let run = canonicalize_run_arg(run)?;
    let request = ControlRequest::Extend {
        add_minutes,
        budget_dollars,
        judge_budget_dollars,
        leg_dollars,
        stall_dollars,
    };
    match control_send(&run, &request)? {
        ControlReply::Ok {
            ends_at: _,
            remaining_minutes,
            part_minutes,
            budget_dollars,
            judge_budget_dollars,
        } => {
            match judge_budget_dollars {
                Some(jbudget) => println!(
                    "smenos: extended current part to {part_minutes:.1} min ({remaining_minutes:.1} min remaining), budget ${budget_dollars:.2}, judge_budget ${jbudget:.2}"
                ),
                None => println!(
                    "smenos: extended current part to {part_minutes:.1} min ({remaining_minutes:.1} min remaining), budget ${budget_dollars:.2}"
                ),
            }
            Ok(())
        }
        ControlReply::Error { error } => Err(error),
        _ => Err("unexpected control reply from supervisor".to_owned()),
    }
}

pub fn modify(run: &Path, agent: &str, arguments: &[String]) -> Result<(), String> {
    let number = parse_agent_number(agent)?;
    let flags = parse_agent_update_flags(arguments, true, false, MODIFY_USAGE)?;
    if flags.is_empty() {
        return Err(format!(
            "give at least one of --name, --brief, --no-brief, --model, --reasoning-effort, --prices, --message or --restart; use `{MODIFY_USAGE}`"
        ));
    }
    let model_without_prices = flags.model.is_some() && flags.prices.is_none();
    let run = canonicalize_run_arg(run)?;
    let (brief, no_brief) = BriefUpdate::into_wire(flags.brief);
    let request = ControlRequest::Modify {
        agent: number,
        name: flags.name,
        brief,
        no_brief,
        model: flags.model,
        reasoning_effort: flags.reasoning_effort,
        prices: flags.prices,
        message: flags.message,
        restart: flags.restart,
    };
    match control_send(&run, &request)? {
        ControlReply::AgentModified {
            agent,
            name,
            model,
            prices,
            task_changed,
            restarted,
        } => {
            let name_label = name.as_deref().unwrap_or("-");
            let action = if restarted {
                "restarted in place"
            } else {
                "updated in place"
            };
            let price_note = if model_without_prices {
                format!(
                    "; kept prices ({},{},{}) - pass --prices to reprice",
                    prices.input, prices.cached_input, prices.output
                )
            } else {
                String::new()
            };
            println!(
                "smenos: agent {agent} {action} (name {name_label}, model {model}, task_changed {task_changed}{price_note})"
            );
            Ok(())
        }
        ControlReply::Error { error } => Err(error),
        _ => Err("unexpected control reply from supervisor".to_owned()),
    }
}

fn replace_offline(run: &Path, number: u32, _lock: File) -> Result<(), String> {
    let config = Config::read(run)?;
    let records = events(run)?;
    let mut journal = open_journal_append(run)?;
    let prior_replaces = records
        .iter()
        .filter(|rec| match &rec.event {
            RunEvent::AgentReplaced { agent, .. } | RunEvent::LegReset { agent, .. } => {
                *agent == number
            }
            _ => false,
        })
        .count() as u64;
    let Some(old_leg) = prior_replaces.checked_add(1) else {
        return Err("agent leg counter reached maximum value".to_owned());
    };
    let Some(new_leg) = old_leg.checked_add(1) else {
        return Err("agent leg counter reached maximum value".to_owned());
    };
    sweep_run_quarantines(run)?;
    if let Some(marker) = read_session_leg(run, number)?
        && marker != SessionLegMarker::Leg(old_leg)
    {
        finish_disk_leg_retirement(run, number, None)?;
        reset_agent_spool_directory(run, number)?;
    }
    let session = session_directory(run, number);
    if !session_entry_exists(run, number)? {
        return Err(format!(
            "agent {number} has no session in {}: it was replaced already or the run never had it; `smenos status` lists the agents",
            run.display()
        ));
    }
    let fallback_prices = if number >= 1 && number <= config.agents {
        config.prices_for_agent(number)
    } else {
        config
            .prices
            .as_ref()
            .unwrap_or(&config.groups[0].slot.prices)
    };
    let fallback_model = if number >= 1 && number <= config.agents {
        config.model_for_agent(number)
    } else {
        config
            .model
            .as_deref()
            .unwrap_or(&config.groups[0].slot.model)
    };
    let mut agent_journal = AgentJournal::new(session.join(AGENT_JOURNAL_FILE_NAME));
    if let Some(warning) = agent_journal.read_for_replace()? {
        eprintln!(
            "smenos: warning: agent {number} journal could not be fully read before replace ({warning}); spend recorded for this session may be incomplete"
        );
    }
    let tokens = agent_journal.tokens();
    let spend_state = agent_spend_state(run, &records, number)?;
    let session_dollars = spend_state.current_session_dollars(tokens, fallback_prices, number)?;
    let (active_model, active_prices) = match spend_state.active_epoch() {
        Some(epoch) => (epoch.model.clone(), epoch.prices.clone()),
        None => (fallback_model.to_owned(), fallback_prices.clone()),
    };
    let trace_offset = begin_disk_leg_retirement(run, number, old_leg)?;
    let name = (number >= 1 && number <= config.agents)
        .then(|| config.slot_name(number).map(str::to_owned))
        .flatten();
    journal.event(&RunEvent::AgentReplaced {
        agent: number,
        leg: new_leg,
        live: false,
        name,
        model: active_model,
        prices: active_prices,
        input_tokens: tokens.input_tokens,
        cached_input_tokens: tokens.cached_input_tokens,
        cache_write_input_tokens: tokens.cache_write_input_tokens,
        output_tokens: tokens.output_tokens,
        dollars: session_dollars,
        new_epoch: None,
        trace_offset,
    })?;
    finish_disk_leg_retirement(run, number, None)?;
    println!(
        "smenos: removed the session of agent {number} ({}); the agent starts fresh at the next `smenos continue`",
        session.display()
    );
    Ok(())
}

pub fn replace(run: &Path, agent: &str, arguments: &[String]) -> Result<(), String> {
    let number = parse_agent_number(agent)?;
    let flags = parse_agent_update_flags(arguments, false, true, REPLACE_USAGE)?;
    let run = canonicalize_run_arg(run)?;
    let lock_file = open_run_dir_for_lock(&run)?;
    match lock_file.try_lock() {
        Ok(()) => {
            if !flags.is_empty() {
                return Err(format!(
                    "live replace options require a running swarm; edit {}, run `smenos replace {} {number}` without options, and run `smenos continue`",
                    run.join(CONFIG_FILE_NAME).display(),
                    run.display()
                ));
            }
            replace_offline(&run, number, lock_file)
        }
        Err(TryLockError::WouldBlock) => {
            let is_offline_eligible = flags.is_empty();
            let model_without_prices = flags.model.is_some() && flags.prices.is_none();
            let (brief, no_brief) = BriefUpdate::into_wire(flags.brief);
            let request = ControlRequest::Replace {
                agent: number,
                name: flags.name,
                brief,
                no_brief,
                provider: flags.provider,
                model: flags.model,
                reasoning_effort: flags.reasoning_effort,
                prices: flags.prices,
                account: flags.account,
                message: flags.message,
            };
            let deadline = Instant::now() + CONTROL_SERVER_IO_TIMEOUT;
            loop {
                match control_send_raw(&run, &request) {
                    Ok(ControlReply::AgentReplaced {
                        agent,
                        name,
                        provider,
                        model,
                        prices,
                    }) => {
                        drop(lock_file);
                        let name_label = name.as_deref().unwrap_or("-");
                        let price_note = if model_without_prices {
                            format!(
                                "; kept prices ({},{},{}) - pass --prices to reprice",
                                prices.input, prices.cached_input, prices.output
                            )
                        } else {
                            String::new()
                        };
                        println!(
                            "smenos: replaced agent {agent} live (name {name_label}, provider {}, model {model}{price_note})",
                            provider.as_str()
                        );
                        return Ok(());
                    }
                    Ok(ControlReply::Error { error }) => return Err(error),
                    Ok(_) => return Err("unexpected control reply from supervisor".to_owned()),
                    Err(ControlSendError::Failed(error)) => return Err(error),
                    Err(ControlSendError::Inactive) => match lock_file.try_lock() {
                        Ok(()) => {
                            if is_offline_eligible {
                                return replace_offline(&run, number, lock_file);
                            }
                            return Err(format!(
                                "live replace options require a running swarm; edit {}, run `smenos replace {} {number}` without options, and run `smenos continue`",
                                run.join(CONFIG_FILE_NAME).display(),
                                run.display()
                            ));
                        }
                        Err(TryLockError::WouldBlock) => {
                            if Instant::now() >= deadline {
                                return Err(format!(
                                    "run {} is locked by an active process whose control socket is not ready; wait a moment and retry `smenos replace`",
                                    run.display()
                                ));
                            }
                            std::thread::sleep(POLL_PAUSE);
                        }
                        Err(TryLockError::Error(error)) => {
                            return Err(format!("cannot lock {}: {error}", run.display()));
                        }
                    },
                }
            }
        }
        Err(TryLockError::Error(error)) => Err(format!("cannot lock {}: {error}", run.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_stop_control_requests_rejected_when_draining_and_interrupted() {
        assert!(!should_reject_non_stop_request(Phase::Running, false));
        assert!(should_reject_non_stop_request(Phase::Running, true));
        assert!(!should_reject_non_stop_request(
            Phase::DrainingJudges,
            false
        ));
        assert!(should_reject_non_stop_request(Phase::DrainingJudges, true));
        assert!(should_reject_non_stop_request(Phase::Ending, false));
        assert!(should_reject_non_stop_request(Phase::Ending, true));
    }
}
