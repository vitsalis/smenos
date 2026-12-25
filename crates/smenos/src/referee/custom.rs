use crate::config::{
    BATON_VARIABLE, BatonMode, PACKAGE_VARIABLE, REFEREE_DIRECTORY_NAME, RUN_VARIABLE, SandboxMode,
    directory_create, file_write_atomic,
};
use crate::fs_safe::remove_dir_all_safe;
use crate::sandbox::{
    BATON_INSIDE, Bind, Bwrap, Confinement, PACKAGE_INSIDE, ResourceLimit, next_scope_unit_name,
    package_binds_for_referee, spawn_host_shell_command,
};
use agent::kill_process_group;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const CUSTOM_REFEREE_STDOUT_BYTES_MAX: usize = 1024 * 1024;
const CUSTOM_REFEREE_STDERR_BYTES_MAX: usize = 4096;
const TMP_DIRECTORY_NAME: &str = "tmp";
const HOME_DIRECTORY_NAME: &str = "home";
const REFEREE_SCRIPT_NAME: &str = "referee.sh";
const SANDBOX_SHELL: &str = "/bin/sh";
const SANDBOX_STAGE_SCRIPT: &str = "/run/smenos-stage.sh";

static REFEREE_UNIT_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RefereeAgentSnapshot {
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RefereeInput {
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
    pub agents: Vec<RefereeAgentSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RefereeAction {
    WarnAgent { agent: u32, message: String },
    ResetLeg { agent: u32, reason: String },
    StopRun { reason: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    pub package_directory: &'a Path,
    pub run_directory: &'a Path,
    pub baton_directory: &'a Path,
    pub input: &'a RefereeInput,
    pub time_limit_seconds: u64,
    pub resource: Option<&'a ResourceLimit>,
}

pub struct CustomRefereeRun {
    child: Child,
    reaped: bool,
    unit: String,
    scratch: PathBuf,
    resource: Option<ResourceLimit>,
    deadline: Option<Instant>,
    stdin_thread: Option<JoinHandle<()>>,
    stdout_thread: Option<JoinHandle<Result<Vec<u8>, String>>>,
    stderr_thread: Option<JoinHandle<String>>,
}

fn status_description(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exited with status {code}"),
        (None, Some(signal)) => format!("was ended by signal {signal}"),
        (None, None) => unreachable!("a process ends with a code or a signal"),
    }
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
        let mut sink = [0_u8; 4096];
        loop {
            match reader.read(&mut sink) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        return Err(format!("custom referee stdout exceeded {max_bytes} bytes"));
    }
    Ok(buf)
}

fn drain_tail_stderr<R: Read>(mut reader: R, max_bytes: usize) -> String {
    let mut ring: Vec<u8> = Vec::with_capacity(max_bytes.min(4096));
    let mut chunk = [0_u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if n >= max_bytes {
                    ring.clear();
                    ring.extend_from_slice(&chunk[n - max_bytes..n]);
                } else {
                    let total = ring.len() + n;
                    if total > max_bytes {
                        ring.drain(..(total - max_bytes));
                    }
                    ring.extend_from_slice(&chunk[..n]);
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&ring)
        .replace('\0', " ")
        .trim()
        .to_owned()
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
            let Some(last_line) = trimmed
                .lines()
                .map(str::trim)
                .rfind(|line| !line.is_empty())
            else {
                return Err(format!("invalid custom referee JSON: {first_err}"));
            };
            serde_json::from_str(last_line)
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
    pub fn start(spec: CustomRefereeStartSpec<'_>) -> Result<Self, String> {
        let seq = REFEREE_UNIT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let unit = next_scope_unit_name("referee", seq);
        let scratch = spec
            .run_directory
            .join(REFEREE_DIRECTORY_NAME)
            .join(seq.to_string());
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
        directory_create(spec.baton_directory)?;

        let mut child = match spec.sandbox {
            SandboxMode::Bwrap => {
                let Some(bwrap) = spec.bwrap else {
                    return Err(
                        "custom referee sandbox is \"bwrap\" but bwrap was not initialized"
                            .to_owned(),
                    );
                };
                let script_path = scratch.join(REFEREE_SCRIPT_NAME);
                let mut script = spec.command.to_owned();
                if !script.ends_with('\n') {
                    script.push('\n');
                }
                file_write_atomic(&script_path, script.as_bytes())?;
                let mut binds = package_binds_for_referee(spec.package_directory)?;
                binds.push(Bind::read_only_mapped(
                    script_path,
                    PathBuf::from(SANDBOX_STAGE_SCRIPT),
                ));
                binds.push(Bind::read_only_mapped(
                    spec.baton_directory.to_path_buf(),
                    PathBuf::from(BATON_INSIDE),
                ));
                binds.push(Bind::read_write(home.clone()));
                let env: [(&str, &OsStr); 3] = [
                    ("HOME", home.as_os_str()),
                    (PACKAGE_VARIABLE, OsStr::new(PACKAGE_INSIDE)),
                    (BATON_VARIABLE, OsStr::new(BATON_INSIDE)),
                ];
                let mut cmd = bwrap.command(
                    Confinement {
                        binds,
                        tmp: &tmp,
                        workdir: Path::new(PACKAGE_INSIDE),
                        path_first: None,
                    },
                    &env,
                    spec.resource,
                    Some(&unit),
                    Path::new(SANDBOX_SHELL),
                    &[OsStr::new(SANDBOX_STAGE_SCRIPT)],
                )?;
                cmd.process_group(0)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|error| format!("cannot start custom referee with sh: {error}"))?
            }
            SandboxMode::None => {
                let env: [(&str, &OsStr); 5] = [
                    ("HOME", home.as_os_str()),
                    ("TMPDIR", tmp.as_os_str()),
                    (PACKAGE_VARIABLE, spec.package_directory.as_os_str()),
                    (BATON_VARIABLE, spec.baton_directory.as_os_str()),
                    (RUN_VARIABLE, spec.run_directory.as_os_str()),
                ];
                spawn_host_shell_command(
                    spec.command,
                    spec.package_directory,
                    &env,
                    spec.resource,
                    Some(&unit),
                )?
            }
        };

        let abort_child = |child: &mut Child| {
            if let Some(res) = spec.resource {
                res.kill_unit(&unit);
            }
            let _ = kill_process_group(child.id());
            let _ = child.wait();
        };

        let stdin_thread = match child.stdin.take() {
            Some(mut stdin_pipe) => {
                let handle = std::thread::Builder::new()
                    .spawn(move || {
                        let _ = stdin_pipe.write_all(&payload);
                    })
                    .map_err(|error| {
                        abort_child(&mut child);
                        format!("cannot start custom referee stdin thread: {error}")
                    })?;
                Some(handle)
            }
            None => None,
        };
        let Some(stdout_pipe) = child.stdout.take() else {
            abort_child(&mut child);
            if let Some(h) = stdin_thread {
                let _ = h.join();
            }
            return Err("custom referee stdout pipe was not captured".to_owned());
        };
        let Some(stderr_pipe) = child.stderr.take() else {
            abort_child(&mut child);
            if let Some(h) = stdin_thread {
                let _ = h.join();
            }
            return Err("custom referee stderr pipe was not captured".to_owned());
        };
        let stdout_thread = match std::thread::Builder::new()
            .spawn(move || read_capped_stdout(stdout_pipe, CUSTOM_REFEREE_STDOUT_BYTES_MAX))
        {
            Ok(handle) => handle,
            Err(error) => {
                abort_child(&mut child);
                if let Some(h) = stdin_thread {
                    let _ = h.join();
                }
                return Err(format!(
                    "cannot start custom referee stdout thread: {error}"
                ));
            }
        };
        let stderr_thread = match std::thread::Builder::new()
            .spawn(move || drain_tail_stderr(stderr_pipe, CUSTOM_REFEREE_STDERR_BYTES_MAX))
        {
            Ok(handle) => handle,
            Err(error) => {
                abort_child(&mut child);
                if let Some(h) = stdin_thread {
                    let _ = h.join();
                }
                let _ = stdout_thread.join();
                return Err(format!(
                    "cannot start custom referee stderr thread: {error}"
                ));
            }
        };
        Ok(Self {
            child,
            reaped: false,
            unit,
            scratch,
            resource: spec.resource.cloned(),
            deadline: Instant::now().checked_add(Duration::from_secs(spec.time_limit_seconds)),
            stdin_thread,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
        })
    }

    fn join_threads(&mut self) -> (Result<Vec<u8>, String>, String) {
        if let Some(handle) = self.stdin_thread.take() {
            let _ = handle.join();
        }
        let stdout_res = match self.stdout_thread.take() {
            Some(handle) => match handle.join() {
                Ok(res) => res,
                Err(_) => Err("custom referee stdout thread panicked".to_owned()),
            },
            None => Ok(Vec::new()),
        };
        let stderr_str = match self.stderr_thread.take() {
            Some(handle) => handle.join().unwrap_or_default(),
            None => String::new(),
        };
        (stdout_res, stderr_str)
    }

    fn kill_cleanup(&mut self, override_resource: Option<&ResourceLimit>) {
        if !self.reaped {
            if let Some(res) = override_resource.or(self.resource.as_ref()) {
                res.kill_unit(&self.unit);
            }
            let _ = kill_process_group(self.child.id());
            let _ = self.child.wait();
            self.reaped = true;
        }
        let _ = self.join_threads();
        let _ = remove_dir_all_safe(&self.scratch);
    }

    pub fn kill(&mut self, resource: Option<&ResourceLimit>) {
        self.kill_cleanup(resource);
    }

    pub fn poll(
        &mut self,
        resource: Option<&ResourceLimit>,
    ) -> Result<Option<CustomRefereeOutcome>, String> {
        if self.reaped {
            return Ok(Some(CustomRefereeOutcome::Failed(
                "custom referee already reaped".to_owned(),
            )));
        }
        let waited = self
            .child
            .try_wait()
            .map_err(|error| format!("cannot wait for custom referee: {error}"))?;
        match waited {
            Some(status) => {
                self.reaped = true;
                if let Some(res) = resource.or(self.resource.as_ref()) {
                    res.kill_unit(&self.unit);
                }
                let _ = kill_process_group(self.child.id());
                let (stdout_res, stderr) = self.join_threads();
                let _ = remove_dir_all_safe(&self.scratch);
                if !status.success() {
                    let how = status_description(status);
                    let detail = if stderr.is_empty() {
                        format!("custom referee {how}")
                    } else {
                        format!("custom referee {how}: {stderr}")
                    };
                    return Ok(Some(CustomRefereeOutcome::Failed(detail)));
                }
                match stdout_res.and_then(|bytes| parse_custom_referee_output(&bytes)) {
                    Ok(output) => Ok(Some(CustomRefereeOutcome::Completed(output))),
                    Err(err) => Ok(Some(CustomRefereeOutcome::Failed(err))),
                }
            }
            None if self.deadline.is_none_or(|limit| Instant::now() < limit) => Ok(None),
            None => {
                self.kill_cleanup(resource);
                Ok(Some(CustomRefereeOutcome::TimedOut))
            }
        }
    }
}

impl Drop for CustomRefereeRun {
    fn drop(&mut self) {
        self.kill_cleanup(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_referee_output_parses_actions_and_rejects_unknown_fields() {
        let valid = br#"{"actions":[{"kind":"warn_agent","agent":1,"message":"wrap up soon"},{"kind":"reset_leg","agent":2,"reason":"stalled"},{"kind":"stop_run","reason":"done"}]}"#;
        let Ok(parsed) = parse_custom_referee_output(valid) else {
            panic!("expected valid custom referee output");
        };
        assert_eq!(parsed.actions.len(), 3);
        assert!(
            parse_custom_referee_output(
                br#"{"actions":[{"kind":"warn_agent","agent":0,"message":"hi"}]}"#
            )
            .is_err()
        );
        assert!(parse_custom_referee_output(br#"{"actions":[],"extra":1}"#).is_err());
    }
}
