use crate::config::{
    BATON_VARIABLE, BatonMode, PACKAGE_VARIABLE, REFEREE_DIRECTORY_NAME, RUN_VARIABLE, SandboxMode,
    directory_create,
};
use crate::fs_safe::remove_dir_all_safe;
use crate::judge::{
    BwrapScriptSpec, PipedChild, PipedChildSpec, TMP_DIRECTORY_NAME, spawn_bwrap_shell_script,
    status_description,
};
use crate::sandbox::{
    BATON_INSIDE, Bind, Bwrap, PACKAGE_INSIDE, ResourceLimit, next_scope_unit_name,
    package_binds_for_referee, spawn_host_shell_command,
};
use crate::session_dir::HOME_DIRECTORY_NAME;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const CUSTOM_REFEREE_STDOUT_BYTES_MAX: usize = 1024 * 1024;
const CUSTOM_REFEREE_STDERR_BYTES_MAX: usize = 4096;
const REFEREE_SCRIPT_NAME: &str = "referee.sh";

static REFEREE_UNIT_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Serialize)]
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

#[derive(Clone, Debug, PartialEq, Serialize)]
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
    pub package_directory: &'a Path,
    pub run_directory: &'a Path,
    pub baton_directory: &'a Path,
    pub input: &'a RefereeInput,
    pub time_limit_seconds: u64,
    pub resource: Option<&'a ResourceLimit>,
}

pub struct CustomRefereeRun {
    process: PipedChild<Vec<u8>>,
    deadline: Option<Instant>,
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

        let child = match spec.sandbox {
            SandboxMode::Bwrap => {
                let Some(bwrap) = spec.bwrap else {
                    unreachable!("bwrap was probed for sandboxed custom referee");
                };
                let mut binds = package_binds_for_referee(spec.package_directory)?;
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

        let process = PipedChild::start(PipedChildSpec {
            child,
            unit,
            scratch,
            memory: spec.resource.cloned(),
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

    pub fn kill(&mut self, resource: Option<&ResourceLimit>) {
        let _ = self.process.kill_and_wait(resource, "custom referee");
        self.process.join_all_threads();
        let _ = self.process.clean_scratch();
    }

    pub fn poll(
        &mut self,
        resource: Option<&ResourceLimit>,
    ) -> Result<Option<CustomRefereeOutcome>, String> {
        assert!(!self.process.is_reaped(), "custom referee already reaped");
        let waited = self.process.try_wait("custom referee")?;
        match waited {
            Some(status) => {
                self.process.kill_unit(resource);
                let (stdout_res, stderr) = self.process.join_pipes("custom referee");
                self.process.clean_scratch()?;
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
                let (_, wait_res) = self.process.kill_and_wait(resource, "custom referee");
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
    use crate::config::file_write_atomic;

    fn sample_referee_input() -> RefereeInput {
        RefereeInput {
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
        }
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
        for dir in [&pkg, &run_dir, &baton] {
            if let Err(err) = directory_create(dir) {
                panic!("mkdir {}: {err}", dir.display());
            }
        }
        let input = sample_referee_input();

        let mut fast = match CustomRefereeRun::start(CustomRefereeStartSpec {
            command: r#"printf '{"actions":[]}\n'"#,
            sandbox: SandboxMode::None,
            bwrap: None,
            package_directory: &pkg,
            run_directory: &run_dir,
            baton_directory: &baton,
            input: &input,
            time_limit_seconds: 30,
            resource: None,
        }) {
            Ok(r) => r,
            Err(err) => panic!("start fast custom referee: {err}"),
        };
        let real_fast_scratch = std::mem::replace(&mut fast.process.scratch, PathBuf::from("/"));
        let fast_res = loop {
            match fast.poll(None) {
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
            package_directory: &pkg,
            run_directory: &run_dir,
            baton_directory: &baton,
            input: &input,
            time_limit_seconds: 30,
            resource: None,
        }) {
            Ok(r) => r,
            Err(err) => panic!("start slow custom referee: {err}"),
        };
        slow.deadline = Instant::now().checked_sub(Duration::from_secs(1));
        let real_slow_scratch = std::mem::replace(&mut slow.process.scratch, PathBuf::from("/"));
        let timeout_res = slow.poll(None);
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
        for dir in [&pkg, &run_dir, &baton] {
            if let Err(err) = directory_create(dir) {
                panic!("mkdir {}: {err}", dir.display());
            }
        }
        let input = sample_referee_input();
        let cmd = r#"sh -c 'printf "%s\n" "$$" > "$1.tmp" && mv "$1.tmp" "$1"; until [ -e "$2" ]; do :; done; printf "survived\n" > "$3"' _ "$PACKAGE/grandchild.pid" "$PACKAGE/release" "$PACKAGE/after.txt" </dev/null >/dev/null 2>&1 &
until [ -e "$PACKAGE/grandchild.pid" ]; do :; done
printf '{"actions":[]}\n'
"#;
        let mut run = match CustomRefereeRun::start(CustomRefereeStartSpec {
            command: cmd,
            sandbox: SandboxMode::None,
            bwrap: None,
            package_directory: &pkg,
            run_directory: &run_dir,
            baton_directory: &baton,
            input: &input,
            time_limit_seconds: 30,
            resource: None,
        }) {
            Ok(r) => r,
            Err(err) => panic!("start custom referee: {err}"),
        };
        let outcome = loop {
            match run.poll(None) {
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
        let gpid = String::from_utf8_lossy(&gpid_bytes).trim().to_owned();
        if let Err(err) = file_write_atomic(&pkg.join("release"), b"go\n") {
            panic!("write release marker: {err}");
        }
        let proc_dir = PathBuf::from(format!("/proc/{gpid}"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while proc_dir.exists() && Instant::now() < deadline {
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
