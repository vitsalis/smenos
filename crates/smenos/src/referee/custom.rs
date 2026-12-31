use crate::config::{
    BATON_VARIABLE, BatonMode, PACKAGE_VARIABLE, PROXY_SOCKET_VARIABLE, Provider,
    REFEREE_DIRECTORY_NAME, REFEREE_MAX_OUTPUT_TOKENS_VARIABLE, REFEREE_MODEL_VARIABLE,
    REFEREE_PROVIDER_VARIABLE, REFEREE_STATE_DIRECTORY_NAME, REFEREE_STATE_VARIABLE, RUN_VARIABLE,
    SandboxMode, directory_create,
};
use crate::fs_safe::{is_real_dir_nofollow, open_regular_nofollow, remove_dir_all_safe};
use crate::judge::{
    BwrapScriptSpec, PIPE_DRAIN_BACKSTOP, PipeDrain, PipedChild, PipedChildSpec,
    SeatbeltScriptSpec, TMP_DIRECTORY_NAME, spawn_bwrap_shell_script, spawn_seatbelt_shell_script,
    status_description,
};
use crate::proxy::PROXY_SOCKET_INSIDE;
use crate::sandbox::{
    BATON_INSIDE, Bind, Bwrap, PACKAGE_INSIDE, REFEREE_STATE_INSIDE, ResourceLimit, Seatbelt,
    SeatbeltSpec, next_scope_unit_name, package_binds_for_referee, referee_allowed_package_dirs,
    spawn_host_shell_command,
};
use crate::session_dir::HOME_DIRECTORY_NAME;
use agent::TraceTurn;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ffi::OsStr;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const CUSTOM_REFEREE_STDOUT_BYTES_MAX: usize = 1024 * 1024;
const CUSTOM_REFEREE_STDERR_BYTES_MAX: usize = 4096;
const TRACE_TAIL_BYTES_MAX: u64 = 64 * 1024;
const TRACE_TAIL_LINES_MAX: usize = 40;
const TRACE_LINE_CHARS_MAX: usize = 240;
const REFEREE_SCRIPT_NAME: &str = "referee.sh";

static REFEREE_UNIT_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkFileEntry {
    pub path: String,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SlotRefereeInput {
    pub agent: u32,
    pub role: String,
    pub baton: BatonMode,
    pub leg: u64,
    pub tool_calls: u64,
    pub leg_submissions: u64,
    pub leg_valid_submissions: u64,
    pub leg_elapsed_seconds: u64,
    pub leg_budget_fraction: Option<f64>,
    pub context_fraction: f64,
    pub work_inventory: Vec<WorkFileEntry>,
    pub work_total_files: usize,
    pub work_inventory_truncated: bool,
    pub recent_trace: Vec<String>,
    pub visible_results: Vec<Value>,
    pub visible_results_total: usize,
    pub referee_warn_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_baton_ids: Option<Vec<u64>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SwarmSlotSummary {
    pub agent: u32,
    pub role: String,
    pub baton: BatonMode,
    pub leg: u64,
    pub active: bool,
    pub running: bool,
    pub pending_submission: bool,
    pub tool_calls: u64,
    pub leg_submissions: u64,
    pub leg_elapsed_seconds: u64,
    pub leg_dollars: f64,
    pub leg_budget_dollars: Option<f64>,
    pub peak_context_tokens: u64,
    pub context_window_tokens: u64,
    pub total_dollars: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SwarmRefereeInput {
    pub elapsed_seconds: u64,
    pub remaining_seconds: u64,
    pub spent_dollars: f64,
    pub budget_dollars: f64,
    pub stall_dollars: Option<f64>,
    pub dollars_since_last_move: f64,
    pub seconds_since_last_move: Option<u64>,
    pub total_submissions: u64,
    pub valid_submissions: u64,
    pub active_baton_ids: Vec<u64>,
    pub agents: Vec<SwarmSlotSummary>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "lowercase")]
pub enum RefereeInput {
    Slot(SlotRefereeInput),
    Swarm(SwarmRefereeInput),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RefereeAction {
    WarnAgent { agent: u32, message: String },
    ResetLeg { agent: u32, reason: String },
    StopRun { reason: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefereeOutput {
    #[serde(default)]
    pub actions: Vec<RefereeAction>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CustomRefereeOutcome {
    Completed(RefereeOutput),
    TimedOut,
    Failed(String),
}

pub struct CustomRefereeStartSpec<'a> {
    pub command: &'a str,
    pub sandbox: SandboxMode,
    pub bwrap: Option<&'a Bwrap>,
    pub seatbelt: Option<&'a Seatbelt>,
    pub package_directory: &'a Path,
    pub run_directory: &'a Path,
    pub baton_directory: Option<&'a Path>,
    pub state_directory: &'a Path,
    pub proxy_socket: Option<&'a Path>,
    pub referee_model: Option<(&'a str, Provider, Option<u64>)>,
    pub input: &'a RefereeInput,
    pub time_limit_seconds: u64,
    pub resource: Option<&'a ResourceLimit>,
}

pub struct CustomRefereeRun {
    process: PipedChild<Vec<u8>>,
    deadline: Option<Instant>,
}

pub fn sanitize_referee_warning(raw: &str, max_chars: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(max_chars));
    let mut pending_space = false;
    let mut count = 0usize;
    for ch in raw.chars() {
        if ch == '\0' {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !cleaned.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count >= max_chars {
                break;
            }
            cleaned.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= max_chars {
            break;
        }
        cleaned.push(ch);
        count += 1;
    }
    cleaned
}

fn summarize_tool_command(args_value: Option<&Value>) -> Option<String> {
    let val = args_value?;
    if let Some(obj) = val.as_object() {
        if let Some(cmd) = obj.get("command").and_then(Value::as_str) {
            return Some(cmd.to_owned());
        }
    } else if let Some(raw) = val.as_str()
        && let Ok(parsed) = serde_json::from_str::<Value>(raw)
        && let Some(cmd) = parsed.get("command").and_then(Value::as_str)
    {
        return Some(cmd.to_owned());
    }
    None
}

fn summarize_trace_turn(turn: &TraceTurn) -> Option<String> {
    let mut parts = Vec::new();
    for item in &turn.output {
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                if let Some(cmd) = summarize_tool_command(item.get("arguments")) {
                    parts.push(format!("{name}: {cmd}"));
                } else {
                    parts.push(name.to_owned());
                }
            }
            Some("tool_use") => {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                if let Some(cmd) = summarize_tool_command(item.get("input")) {
                    parts.push(format!("{name}: {cmd}"));
                } else {
                    parts.push(name.to_owned());
                }
            }
            Some("message") => {
                if let Some(content) = item.get("content").and_then(Value::as_array) {
                    for block in content {
                        if let Some(text) = block.get("text").and_then(Value::as_str) {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                parts.push(trimmed.to_owned());
                            }
                        }
                    }
                }
            }
            Some("text") => {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_owned());
                    }
                }
            }
            _ => {
                if let Some(calls) = item.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let func = call.get("function");
                        let name = func
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("tool");
                        if let Some(cmd) =
                            summarize_tool_command(func.and_then(|f| f.get("arguments")))
                        {
                            parts.push(format!("{name}: {cmd}"));
                        } else {
                            parts.push(name.to_owned());
                        }
                    }
                } else if let Some(text) = item.get("content").and_then(Value::as_str) {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        parts.push(trimmed.to_owned());
                    }
                }
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    let prefix = format!("turn {}: ", turn.turn);
    let body = sanitize_referee_warning(
        &parts.join(" | "),
        TRACE_LINE_CHARS_MAX.saturating_sub(prefix.len()),
    );
    (!body.is_empty()).then(|| format!("{prefix}{body}"))
}

pub fn read_recent_trace_lines(trace_path: &Path, start_offset: u64) -> Vec<String> {
    let Ok(mut file) = open_regular_nofollow(trace_path) else {
        return Vec::new();
    };
    let Ok(file_len) = file.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    if file_len <= start_offset {
        return Vec::new();
    }
    let tail_start = start_offset.max(file_len.saturating_sub(TRACE_TAIL_BYTES_MAX));
    let skipped_partial = tail_start > start_offset;
    if file.seek(SeekFrom::Start(tail_start)).is_err() {
        return Vec::new();
    }
    let to_read = (file_len - tail_start).min(TRACE_TAIL_BYTES_MAX);
    let mut buf = Vec::with_capacity(to_read as usize);
    if file.take(to_read).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let slice = if skipped_partial {
        match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => &buf[pos + 1..],
            None => return Vec::new(),
        }
    } else {
        &buf[..]
    };
    let text = String::from_utf8_lossy(slice);
    let mut lines = Vec::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(turn) = serde_json::from_str::<TraceTurn>(trimmed)
            && let Some(summary) = summarize_trace_turn(&turn)
        {
            lines.push(summary);
        }
    }
    if lines.len() > TRACE_TAIL_LINES_MAX {
        lines.drain(..(lines.len() - TRACE_TAIL_LINES_MAX));
    }
    lines
}

fn read_capped_stdout<R: Read>(mut reader: R, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    reader
        .by_ref()
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|error| format!("cannot read custom referee stdout: {error}"))?;
    if buf.len() > max_bytes {
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
        return Err(format!("custom referee stdout exceeded {max_bytes} bytes"));
    }
    Ok(buf)
}

pub fn parse_custom_referee_output(stdout_bytes: &[u8]) -> Result<RefereeOutput, String> {
    let raw = std::str::from_utf8(stdout_bytes)
        .map_err(|error| format!("custom referee stdout is not valid UTF-8: {error}"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("custom referee printed nothing on stdout".to_owned());
    }
    let parsed: RefereeOutput = match serde_json::from_str(trimmed) {
        Ok(out) => out,
        Err(first_err) => {
            let Some((_, last_line)) = trimmed.rsplit_once('\n') else {
                return Err(format!("invalid custom referee JSON: {first_err}"));
            };
            serde_json::from_str(last_line.trim())
                .map_err(|_| format!("invalid custom referee JSON: {first_err}"))?
        }
    };
    for action in &parsed.actions {
        match action {
            RefereeAction::WarnAgent { agent, message } => {
                if *agent == 0 {
                    return Err("custom referee warn_agent has agent 0".to_owned());
                }
                if message.contains('\0') || message.trim().is_empty() {
                    return Err(
                        "custom referee warn_agent requires a non-empty plain-text message"
                            .to_owned(),
                    );
                }
            }
            RefereeAction::ResetLeg { agent, reason } => {
                if *agent == 0 {
                    return Err("custom referee reset_leg has agent 0".to_owned());
                }
                if reason.contains('\0') {
                    return Err("custom referee reset_leg reason contains NUL".to_owned());
                }
            }
            RefereeAction::StopRun { reason } => {
                if reason.contains('\0') {
                    return Err("custom referee stop_run reason contains NUL".to_owned());
                }
            }
        }
    }
    Ok(parsed)
}

impl CustomRefereeRun {
    fn ensure_real_dir(path: &Path, label: &str) -> Result<(), String> {
        if !is_real_dir_nofollow(path)? {
            directory_create(path)?;
            if !is_real_dir_nofollow(path)? {
                return Err(format!(
                    "{label} {} is not a real directory",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    pub fn start(spec: CustomRefereeStartSpec<'_>) -> Result<Self, String> {
        let seq = REFEREE_UNIT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let unit = next_scope_unit_name("referee", seq);
        let referee_root = spec.run_directory.join(REFEREE_DIRECTORY_NAME);
        Self::ensure_real_dir(&referee_root, "referee directory")?;
        let state_root = spec.run_directory.join(REFEREE_STATE_DIRECTORY_NAME);
        Self::ensure_real_dir(&state_root, "referee state directory")?;
        if let Some(parent) = spec.state_directory.parent()
            && parent != state_root
        {
            Self::ensure_real_dir(parent, "referee state parent directory")?;
        }
        Self::ensure_real_dir(spec.state_directory, "referee state path")?;
        let scratch = referee_root.join(seq.to_string());
        remove_dir_all_safe(&scratch)?;
        directory_create(&scratch)?;
        match Self::start_in_scratch(spec, unit, scratch.clone()) {
            Ok(started) => Ok(started),
            Err(error) => {
                let _ = remove_dir_all_safe(&scratch);
                Err(error)
            }
        }
    }

    fn start_in_scratch(
        spec: CustomRefereeStartSpec<'_>,
        unit: String,
        scratch: PathBuf,
    ) -> Result<Self, String> {
        let Ok(mut payload) = serde_json::to_vec(spec.input) else {
            unreachable!("RefereeInput serializes to JSON");
        };
        payload.push(b'\n');
        let tmp = scratch.join(TMP_DIRECTORY_NAME);
        let home = scratch.join(HOME_DIRECTORY_NAME);
        directory_create(&tmp)?;
        directory_create(&home)?;
        if let Some(baton_dir) = spec.baton_directory {
            directory_create(baton_dir)?;
        }

        let child = match spec.sandbox {
            SandboxMode::Bwrap => {
                let Some(bwrap) = spec.bwrap else {
                    unreachable!("bwrap was probed for sandboxed custom referee");
                };
                let mut binds = package_binds_for_referee(spec.package_directory)?;
                binds.push(Bind::read_write_mapped(
                    spec.state_directory.to_path_buf(),
                    PathBuf::from(REFEREE_STATE_INSIDE),
                ));
                binds.push(Bind::read_write(home.clone()));
                let mut env: Vec<(&str, &OsStr)> = vec![
                    ("HOME", home.as_os_str()),
                    (PACKAGE_VARIABLE, OsStr::new(PACKAGE_INSIDE)),
                    (REFEREE_STATE_VARIABLE, OsStr::new(REFEREE_STATE_INSIDE)),
                ];
                if let Some(baton_dir) = spec.baton_directory {
                    binds.push(Bind::read_only_mapped(
                        baton_dir.to_path_buf(),
                        PathBuf::from(BATON_INSIDE),
                    ));
                    env.push((BATON_VARIABLE, OsStr::new(BATON_INSIDE)));
                }
                let max_out_str: Option<String>;
                if let (Some(sock), Some((model_name, provider, max_output_tokens))) =
                    (spec.proxy_socket, spec.referee_model)
                {
                    binds.push(Bind::read_only_mapped(
                        sock.to_path_buf(),
                        PathBuf::from(PROXY_SOCKET_INSIDE),
                    ));
                    env.push((PROXY_SOCKET_VARIABLE, OsStr::new(PROXY_SOCKET_INSIDE)));
                    env.push((REFEREE_MODEL_VARIABLE, OsStr::new(model_name)));
                    env.push((REFEREE_PROVIDER_VARIABLE, OsStr::new(provider.as_str())));
                    max_out_str = max_output_tokens.map(|val| val.to_string());
                    if let Some(val_str) = max_out_str.as_deref() {
                        env.push((REFEREE_MAX_OUTPUT_TOKENS_VARIABLE, OsStr::new(val_str)));
                    }
                }
                spawn_bwrap_shell_script(BwrapScriptSpec {
                    bwrap,
                    script_path: scratch.join(REFEREE_SCRIPT_NAME),
                    command: spec.command,
                    binds,
                    tmp: &tmp,
                    workdir: Path::new(PACKAGE_INSIDE),
                    env: &env,
                    memory: spec.resource,
                    unit: &unit,
                    label: "custom referee",
                })?
            }
            SandboxMode::Seatbelt => {
                let Some(seatbelt) = spec.seatbelt else {
                    unreachable!("seatbelt was probed for sandboxed custom referee");
                };
                let mut ro_roots = referee_allowed_package_dirs(spec.package_directory)?;
                let mut env: Vec<(&str, &OsStr)> = vec![
                    (PACKAGE_VARIABLE, spec.package_directory.as_os_str()),
                    (REFEREE_STATE_VARIABLE, spec.state_directory.as_os_str()),
                ];
                if let Some(baton_dir) = spec.baton_directory {
                    ro_roots.push(baton_dir.to_path_buf());
                    env.push((BATON_VARIABLE, baton_dir.as_os_str()));
                }
                let max_out_str: Option<String>;
                let mut proxy_sock = None;
                if let (Some(sock), Some((model_name, provider, max_output_tokens))) =
                    (spec.proxy_socket, spec.referee_model)
                {
                    proxy_sock = Some(sock);
                    env.push((PROXY_SOCKET_VARIABLE, sock.as_os_str()));
                    env.push((REFEREE_MODEL_VARIABLE, OsStr::new(model_name)));
                    env.push((REFEREE_PROVIDER_VARIABLE, OsStr::new(provider.as_str())));
                    max_out_str = max_output_tokens.map(|val| val.to_string());
                    if let Some(val_str) = max_out_str.as_deref() {
                        env.push((REFEREE_MAX_OUTPUT_TOKENS_VARIABLE, OsStr::new(val_str)));
                    }
                }
                spawn_seatbelt_shell_script(SeatbeltScriptSpec {
                    seatbelt,
                    script_path: scratch.join(REFEREE_SCRIPT_NAME),
                    command: spec.command,
                    seatbelt_spec: SeatbeltSpec {
                        read_only_roots: ro_roots,
                        read_only_files: vec![spec.package_directory.to_path_buf()],
                        metadata_only_dirs: Vec::new(),
                        denied_subpaths: Vec::new(),
                        read_write_roots: vec![spec.state_directory.to_path_buf(), home.clone()],
                        proxy_socket: proxy_sock,
                        allow_host_network: false,
                        allow_posix_sem: true,
                        home: &home,
                        tmp: &tmp,
                        workdir: spec.package_directory,
                        path_first: None,
                    },
                    env: &env,
                    memory: spec.resource,
                    unit: &unit,
                    label: "custom referee",
                })?
            }
            SandboxMode::None => {
                let mut env: Vec<(&str, &OsStr)> = vec![
                    ("HOME", home.as_os_str()),
                    ("TMPDIR", tmp.as_os_str()),
                    (PACKAGE_VARIABLE, spec.package_directory.as_os_str()),
                    (RUN_VARIABLE, spec.run_directory.as_os_str()),
                    (REFEREE_STATE_VARIABLE, spec.state_directory.as_os_str()),
                ];
                if let Some(baton_dir) = spec.baton_directory {
                    env.push((BATON_VARIABLE, baton_dir.as_os_str()));
                }
                spawn_host_shell_command(
                    spec.command,
                    spec.package_directory,
                    &env,
                    spec.resource,
                    Some(&unit),
                )?
            }
        };

        let process = PipedChild::start(PipedChildSpec {
            child,
            unit,
            scratch,
            memory: spec.resource.cloned(),
            reap_scope_on_exit: spec.sandbox == SandboxMode::Seatbelt,
            stdin_payload: payload,
            label: "custom referee",
            stderr_max_bytes: CUSTOM_REFEREE_STDERR_BYTES_MAX,
            stdout_reader: |stdout_pipe| {
                read_capped_stdout(stdout_pipe, CUSTOM_REFEREE_STDOUT_BYTES_MAX)
            },
        })?;
        Ok(Self {
            process,
            deadline: Instant::now().checked_add(Duration::from_secs(spec.time_limit_seconds)),
        })
    }

    pub fn kill(&mut self) {
        let _ = self.process.kill_and_wait("custom referee");
        self.process.join_all_threads();
        let _ = self.process.clean_scratch();
    }

    pub fn poll(&mut self) -> Result<Option<CustomRefereeOutcome>, String> {
        assert!(!self.process.is_reaped(), "custom referee already reaped");
        let waited = self.process.try_wait("custom referee")?;
        match waited {
            Some(status) => {
                self.process.kill_unit();
                let drain = self.process.join_pipes("custom referee");
                self.process.clean_scratch()?;
                match drain {
                    PipeDrain::TimedOut { which } => {
                        Ok(Some(CustomRefereeOutcome::Failed(format!(
                            "custom referee {} while a detached background process held {which} open past {} s",
                            status_description(status),
                            PIPE_DRAIN_BACKSTOP.as_secs()
                        ))))
                    }
                    PipeDrain::Ready { stdout, stderr } => {
                        if !status.success() {
                            let how = status_description(status);
                            let detail = if stderr.is_empty() {
                                format!("custom referee {how}")
                            } else {
                                format!("custom referee {how}: {stderr}")
                            };
                            return Ok(Some(CustomRefereeOutcome::Failed(detail)));
                        }
                        match stdout.and_then(|bytes| parse_custom_referee_output(&bytes)) {
                            Ok(output) => Ok(Some(CustomRefereeOutcome::Completed(output))),
                            Err(err) => Ok(Some(CustomRefereeOutcome::Failed(err))),
                        }
                    }
                }
            }
            None if self.deadline.is_none_or(|limit| Instant::now() < limit) => Ok(None),
            None => {
                let (_, wait_res) = self.process.kill_and_wait("custom referee");
                self.process.join_all_threads();
                let clean_res = self.process.clean_scratch();
                wait_res?;
                clean_res?;
                Ok(Some(CustomRefereeOutcome::TimedOut))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_safe::file_write_atomic;

    fn sample_referee_input() -> RefereeInput {
        RefereeInput::Swarm(SwarmRefereeInput {
            elapsed_seconds: 1,
            remaining_seconds: 59,
            spent_dollars: 0.0,
            budget_dollars: 10.0,
            stall_dollars: None,
            dollars_since_last_move: 0.0,
            seconds_since_last_move: None,
            total_submissions: 0,
            valid_submissions: 0,
            active_baton_ids: Vec::new(),
            agents: Vec::new(),
        })
    }

    #[test]
    fn custom_referee_poll_propagates_scratch_cleanup_errors_on_exit_and_timeout() {
        let root = std::env::temp_dir().join(format!(
            "smenos-custom-ref-bug096-{}-{}",
            std::process::id(),
            REFEREE_UNIT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = remove_dir_all_safe(&root);
        let pkg = root.join("pkg");
        let run_dir = root.join("run");
        let baton = root.join("baton");
        let state = run_dir.join(REFEREE_STATE_DIRECTORY_NAME).join("swarm");
        for dir in [&pkg, &run_dir, &baton, &state] {
            if let Err(err) = directory_create(dir) {
                panic!("mkdir {}: {err}", dir.display());
            }
        }
        let input = sample_referee_input();

        let mut fast = match CustomRefereeRun::start(CustomRefereeStartSpec {
            command: r#"printf '{"actions":[]}\n'"#,
            sandbox: SandboxMode::None,
            bwrap: None,
            seatbelt: None,
            package_directory: &pkg,
            run_directory: &run_dir,
            baton_directory: Some(&baton),
            state_directory: &state,
            proxy_socket: None,
            referee_model: None,
            input: &input,
            time_limit_seconds: 30,
            resource: None,
        }) {
            Ok(r) => r,
            Err(err) => panic!("start fast custom referee: {err}"),
        };
        let real_fast_scratch = std::mem::replace(&mut fast.process.scratch, PathBuf::from("/"));
        let fast_res = loop {
            match fast.poll() {
                Ok(None) => std::thread::yield_now(),
                other => break other,
            }
        };
        fast.process.scratch = real_fast_scratch;
        let _ = remove_dir_all_safe(&fast.process.scratch);
        match fast_res {
            Err(err) => assert!(
                err.contains("cannot remove root directory"),
                "unexpected exit cleanup error: {err}"
            ),
            Ok(outcome) => panic!("expected scratch cleanup error on exit, got {outcome:?}"),
        }

        let mut slow = match CustomRefereeRun::start(CustomRefereeStartSpec {
            command: r#"until [ -e "$PACKAGE/release" ]; do :; done"#,
            sandbox: SandboxMode::None,
            bwrap: None,
            seatbelt: None,
            package_directory: &pkg,
            run_directory: &run_dir,
            baton_directory: Some(&baton),
            state_directory: &state,
            proxy_socket: None,
            referee_model: None,
            input: &input,
            time_limit_seconds: 30,
            resource: None,
        }) {
            Ok(r) => r,
            Err(err) => panic!("start slow custom referee: {err}"),
        };
        slow.deadline = Instant::now().checked_sub(Duration::from_secs(1));
        let real_slow_scratch = std::mem::replace(&mut slow.process.scratch, PathBuf::from("/"));
        let timeout_res = slow.poll();
        slow.process.scratch = real_slow_scratch;
        let _ = file_write_atomic(&pkg.join("release"), b"");
        let _ = remove_dir_all_safe(&slow.process.scratch);
        let _ = remove_dir_all_safe(&root);
        match timeout_res {
            Err(err) => assert!(
                err.contains("cannot remove root directory"),
                "unexpected timeout cleanup error: {err}"
            ),
            Ok(outcome) => panic!("expected scratch cleanup error on timeout, got {outcome:?}"),
        }
    }

    #[test]
    fn custom_referee_poll_does_not_group_kill_after_reaping_exited_child() {
        use crate::fs_safe::read_regular_nofollow;

        let root = std::env::temp_dir().join(format!(
            "smenos-custom-ref-noreap-kill-{}-{}",
            std::process::id(),
            REFEREE_UNIT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = remove_dir_all_safe(&root);
        let pkg = root.join("pkg");
        let run_dir = root.join("run");
        let baton = root.join("baton");
        let state = run_dir.join(REFEREE_STATE_DIRECTORY_NAME).join("swarm");
        for dir in [&pkg, &run_dir, &baton, &state] {
            if let Err(err) = directory_create(dir) {
                panic!("mkdir {}: {err}", dir.display());
            }
        }
        let input = sample_referee_input();
        let cmd = r#"sh -c 'printf "%s\n" "$$" > "$1.tmp" && mv "$1.tmp" "$1"; until [ -e "$2" ]; do :; done; printf "survived\n" > "$3.tmp" && mv "$3.tmp" "$3"' _ "$PACKAGE/grandchild.pid" "$PACKAGE/release" "$PACKAGE/after.txt" </dev/null >/dev/null 2>&1 &
until [ -e "$PACKAGE/grandchild.pid" ]; do :; done
printf '{"actions":[]}\n'
"#;
        let mut run = match CustomRefereeRun::start(CustomRefereeStartSpec {
            command: cmd,
            sandbox: SandboxMode::None,
            bwrap: None,
            seatbelt: None,
            package_directory: &pkg,
            run_directory: &run_dir,
            baton_directory: Some(&baton),
            state_directory: &state,
            proxy_socket: None,
            referee_model: None,
            input: &input,
            time_limit_seconds: 30,
            resource: None,
        }) {
            Ok(r) => r,
            Err(err) => panic!("start custom referee: {err}"),
        };
        let outcome = loop {
            match run.poll() {
                Ok(Some(out)) => break out,
                Ok(None) => std::thread::yield_now(),
                Err(err) => panic!("poll custom referee: {err}"),
            }
        };
        assert_eq!(
            outcome,
            CustomRefereeOutcome::Completed(RefereeOutput::default())
        );
        let gpid_bytes = match read_regular_nofollow(&pkg.join("grandchild.pid"), 64) {
            Ok(bytes) => bytes,
            Err(err) => panic!("read grandchild.pid: {err}"),
        };
        assert!(!String::from_utf8_lossy(&gpid_bytes).trim().is_empty());
        if let Err(err) = file_write_atomic(&pkg.join("release"), b"go\n") {
            panic!("write release marker: {err}");
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pkg.join("after.txt").exists() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let after = read_regular_nofollow(&pkg.join("after.txt"), 64).ok();
        let _ = remove_dir_all_safe(&root);
        assert_eq!(
            after.as_deref(),
            Some(&b"survived\n"[..]),
            "custom referee poll must not call kill_process_group using a reaped PID"
        );
    }
}
