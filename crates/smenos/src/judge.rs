mod test_cli;
mod verdict;

use crate::config::{
    BATON_VARIABLE, JUDGE_DIRECTORY_NAME, JUDGE_MODEL_VARIABLE, JUDGE_PROVIDER_VARIABLE, ModelSpec,
    Objective, PACKAGE_VARIABLE, PROXY_SOCKET_VARIABLE, Package, Prices, RUN_VARIABLE,
    SUBMISSION_VARIABLE, SandboxMode, directory_create, file_write_atomic, files_copy,
    files_regular,
};
use crate::fs_safe::remove_dir_all_safe;
use crate::proxy::{PROXY_SOCKET_INSIDE, Proxy};
use crate::results::{FaultKind, Score, Verdict};
use crate::sandbox::{
    BATON_INSIDE, Bind, Bwrap, Confinement, PACKAGE_INSIDE, ResourceLimit, SUBMISSION_INSIDE,
    next_scope_unit_name, package_binds_for_judge, spawn_host_shell_command,
};
use agent::kill_process_group as group_kill;
use serde::Serialize;
use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
pub use test_cli::test_judge_cli;
use verdict::{
    JUDGE_VERDICT_LINE_BYTES_MAX, LastLine, judge_fault, read_last_nonempty_line_stream,
    stdout_outcome,
};
pub use verdict::{duplicate_finding_for_mode, withdraws_wrong};

pub const POLL_PAUSE: Duration = Duration::from_millis(20);
pub(super) const SUBMISSION_STAGE_NAME: &str = "submission";
pub(super) const BATON_STAGE_NAME: &str = "baton";
const TMP_DIRECTORY_NAME: &str = "tmp";
const HOME_DIRECTORY_NAME: &str = "home";
const SANDBOX_SHELL: &str = "/bin/sh";
const JUDGE_SCRIPT_NAME: &str = "judge.sh";
const SANDBOX_STAGE_SCRIPT: &str = "/run/smenos-stage.sh";
const TAIL_NOTE_BYTES_MAX: usize = 4096;
pub(super) const JUDGE_BWRAP_RESERVED_PATHS: [&str; 6] = [
    SUBMISSION_INSIDE,
    BATON_INSIDE,
    PROXY_SOCKET_INSIDE,
    SANDBOX_STAGE_SCRIPT,
    "/dev",
    "/proc",
];

static UNIT_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_unit_name() -> String {
    let seq = UNIT_COUNTER.fetch_add(1, Ordering::Relaxed);
    next_scope_unit_name("judge", seq)
}

#[derive(Clone, Debug, Serialize)]
pub struct JudgeInput<'a> {
    pub submission_id: u64,
    pub agent: Option<u32>,
    pub role: Option<&'a str>,
    pub leg: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Settled(Judgment),
    Retry { feedback: String },
    UsageLimit(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Judgment {
    Valid {
        score: Score,
        withdraws: Vec<u64>,
        feedback: String,
        summary: Option<String>,
        spend_dollars: Option<f64>,
    },
    Invalid {
        code: Option<String>,
        feedback: String,
        summary: Option<String>,
        spend_dollars: Option<f64>,
    },
    JudgeFault {
        fault: FaultKind,
        feedback: String,
        spend_dollars: Option<f64>,
    },
}

impl Judgment {
    pub fn spend_dollars(&self) -> Option<f64> {
        match self {
            Judgment::Valid { spend_dollars, .. }
            | Judgment::Invalid { spend_dollars, .. }
            | Judgment::JudgeFault { spend_dollars, .. } => *spend_dollars,
        }
    }

    pub fn with_spend_dollars(mut self, spend: Option<f64>) -> Self {
        match &mut self {
            Judgment::Valid { spend_dollars, .. }
            | Judgment::Invalid { spend_dollars, .. }
            | Judgment::JudgeFault { spend_dollars, .. } => {
                *spend_dollars = spend;
            }
        }
        self
    }

    pub fn into_verdict(self) -> (Verdict, Vec<u64>, Option<f64>) {
        match self {
            Judgment::Valid {
                score,
                withdraws,
                feedback,
                summary,
                spend_dollars,
            } => (
                Verdict::Valid {
                    score,
                    withdraws: withdraws.clone(),
                    withdrawn_by: None,
                    feedback,
                    summary,
                },
                withdraws,
                spend_dollars,
            ),
            Judgment::Invalid {
                code,
                feedback,
                summary,
                spend_dollars,
            } => (
                Verdict::Invalid {
                    code,
                    feedback,
                    summary,
                },
                Vec::new(),
                spend_dollars,
            ),
            Judgment::JudgeFault {
                fault,
                feedback,
                spend_dollars,
            } => (
                Verdict::JudgeFault { fault, feedback },
                Vec::new(),
                spend_dollars,
            ),
        }
    }
}

pub struct JudgeRuntime<'a> {
    pub bwrap: Option<&'a Bwrap>,
    pub proxy: Option<&'a Proxy>,
    pub judge_model: Option<&'a ModelSpec>,
    pub judge_prices: Option<&'a Prices>,
    pub judge_memory: Option<&'a ResourceLimit>,
}

pub struct Judging {
    objective: Objective,
    scratch: PathBuf,
    slot: usize,
    invocation_id: u64,
    child: Child,
    stdin_thread: Option<JoinHandle<()>>,
    stdout_thread: Option<JoinHandle<Result<LastLine, String>>>,
    stderr_thread: Option<JoinHandle<String>>,
    unit: String,
    memory: Option<ResourceLimit>,
    time_limit_seconds: u64,
    deadline: Option<Instant>,
    reaped: bool,
}

impl Drop for Judging {
    fn drop(&mut self) {
        if !self.reaped {
            if let Some(mem) = &self.memory {
                mem.kill_unit(&self.unit);
            }
            let _ = group_kill(self.child.id());
            let _ = self.child.wait();
            if let Some(handle) = self.stdin_thread.take() {
                let _ = handle.join();
            }
            if let Some(handle) = self.stdout_thread.take() {
                let _ = handle.join();
            }
            if let Some(handle) = self.stderr_thread.take() {
                let _ = handle.join();
            }
            let _ = remove_dir_all_safe(&self.scratch);
            self.reaped = true;
        }
    }
}

fn status_description(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exited with status {code}"),
        (None, Some(signal)) => format!("was ended by signal {signal}"),
        (None, None) => unreachable!("a process ends with a code or a signal"),
    }
}

fn drain_tail_note<R: Read>(mut reader: R, max_bytes: usize) -> String {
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

struct SpawnJudgeSpec<'a> {
    command: &'a str,
    unit: &'a str,
    sandbox: SandboxMode,
    memory: Option<&'a ResourceLimit>,
    bwrap: Option<&'a Bwrap>,
    run: &'a Path,
    package_directory: &'a Path,
    scratch: &'a Path,
    submission_dir: &'a Path,
    baton_dir: &'a Path,
    tmp: &'a Path,
    home: &'a Path,
    proxy_socket: Option<&'a Path>,
    judge_model: Option<&'a ModelSpec>,
}

fn spawn_judge(spec: SpawnJudgeSpec<'_>) -> Result<Child, String> {
    directory_create(spec.tmp)?;
    directory_create(spec.home)?;
    let child = match spec.sandbox {
        SandboxMode::None => {
            let staged_submission = spec.scratch.join(SUBMISSION_STAGE_NAME);
            let sub_files = files_regular(spec.submission_dir)?;
            directory_create(&staged_submission)?;
            files_copy(spec.submission_dir, &sub_files, &staged_submission)?;
            let mut env: Vec<(&str, &OsStr)> = vec![
                ("HOME", spec.home.as_os_str()),
                ("TMPDIR", spec.tmp.as_os_str()),
                (PACKAGE_VARIABLE, spec.package_directory.as_os_str()),
                (SUBMISSION_VARIABLE, staged_submission.as_os_str()),
                (BATON_VARIABLE, spec.baton_dir.as_os_str()),
                (RUN_VARIABLE, spec.run.as_os_str()),
            ];
            if let Some(sock) = spec.proxy_socket {
                env.push((PROXY_SOCKET_VARIABLE, sock.as_os_str()));
                if let Some(model_spec) = spec.judge_model {
                    env.push((JUDGE_MODEL_VARIABLE, OsStr::new(&model_spec.model)));
                    env.push((
                        JUDGE_PROVIDER_VARIABLE,
                        OsStr::new(model_spec.provider.as_str()),
                    ));
                }
            }
            spawn_host_shell_command(
                spec.command,
                &staged_submission,
                &env,
                spec.memory,
                Some(spec.unit),
            )?
        }
        SandboxMode::Bwrap => {
            let Some(bwrap) = spec.bwrap else {
                unreachable!("bwrap was probed for sandboxed judge");
            };
            let script_path = spec.scratch.join(JUDGE_SCRIPT_NAME);
            let mut script = spec.command.to_owned();
            if !script.ends_with('\n') {
                script.push('\n');
            }
            file_write_atomic(&script_path, script.as_bytes())?;
            let mut binds = package_binds_for_judge(spec.package_directory)?;
            binds.push(Bind::read_only_mapped(
                script_path,
                PathBuf::from(SANDBOX_STAGE_SCRIPT),
            ));
            binds.push(Bind::read_only_mapped(
                spec.submission_dir.to_path_buf(),
                PathBuf::from(SUBMISSION_INSIDE),
            ));
            binds.push(Bind::read_only_mapped(
                spec.baton_dir.to_path_buf(),
                PathBuf::from(BATON_INSIDE),
            ));
            binds.push(Bind::read_write(spec.home.to_path_buf()));
            let mut env: Vec<(&str, &OsStr)> = vec![
                ("HOME", spec.home.as_os_str()),
                (PACKAGE_VARIABLE, OsStr::new(PACKAGE_INSIDE)),
                (SUBMISSION_VARIABLE, OsStr::new(SUBMISSION_INSIDE)),
                (BATON_VARIABLE, OsStr::new(BATON_INSIDE)),
            ];
            if let Some(host_socket) = spec.proxy_socket {
                binds.push(Bind::read_only_mapped(
                    host_socket.to_path_buf(),
                    PathBuf::from(PROXY_SOCKET_INSIDE),
                ));
                env.push((PROXY_SOCKET_VARIABLE, OsStr::new(PROXY_SOCKET_INSIDE)));
                if let Some(model_spec) = spec.judge_model {
                    env.push((JUDGE_MODEL_VARIABLE, OsStr::new(&model_spec.model)));
                    env.push((
                        JUDGE_PROVIDER_VARIABLE,
                        OsStr::new(model_spec.provider.as_str()),
                    ));
                }
            }
            let mut command = bwrap.command(
                Confinement {
                    binds,
                    tmp: spec.tmp,
                    workdir: Path::new(SUBMISSION_INSIDE),
                    path_first: None,
                },
                &env,
                spec.memory,
                Some(spec.unit),
                Path::new(SANDBOX_SHELL),
                &[OsStr::new(SANDBOX_STAGE_SCRIPT)],
            )?;
            command
                .process_group(0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|error| format!("cannot start the judge with sh: {error}"))?
        }
    };
    Ok(child)
}

fn compute_invocation_spend_dollars(
    slot: usize,
    invocation_id: u64,
    runtime: &JudgeRuntime<'_>,
) -> Result<Option<f64>, String> {
    let (Some(proxy), Some(prices)) = (runtime.proxy, runtime.judge_prices) else {
        return Ok(None);
    };
    let tokens = proxy.judge_invocation_tokens(slot, invocation_id);
    let dollars = tokens.dollars(prices)?;
    Ok(Some(if dollars == 0.0 { 0.0 } else { dollars }))
}

impl Judging {
    pub fn start(
        run: &Path,
        package: &Package,
        input: JudgeInput<'_>,
        submission_dir: &Path,
        baton_dir: &Path,
        slot: usize,
        runtime: &JudgeRuntime<'_>,
    ) -> Result<Self, String> {
        let scratch = run
            .join(JUDGE_DIRECTORY_NAME)
            .join(input.submission_id.to_string());
        assert!(
            !scratch.exists(),
            "submission {} does not have an active judge scratch directory",
            input.submission_id
        );
        directory_create(&scratch)?;
        match Self::start_in_scratch(
            run,
            package,
            &input,
            (submission_dir, baton_dir, &scratch),
            slot,
            runtime,
        ) {
            Ok(judging) => Ok(judging),
            Err(error) => {
                let _ = remove_dir_all_safe(&scratch);
                Err(error)
            }
        }
    }

    fn start_in_scratch(
        run: &Path,
        package: &Package,
        input: &JudgeInput<'_>,
        dirs: (&Path, &Path, &Path),
        slot: usize,
        runtime: &JudgeRuntime<'_>,
    ) -> Result<Self, String> {
        let (submission_dir, baton_dir, scratch) = dirs;
        let judge = &package.manifest.judge;
        let tmp = scratch.join(TMP_DIRECTORY_NAME);
        let home = scratch.join(HOME_DIRECTORY_NAME);
        let unit = next_unit_name();
        let (invocation_id, proxy_socket) = match runtime.proxy {
            Some(proxy) => (
                proxy.begin_judge_slot_invocation(slot),
                proxy.judge_slot_socket(slot),
            ),
            None => (0, None),
        };
        let Ok(mut stdin_payload) = serde_json::to_vec(input) else {
            unreachable!("JudgeInput serializes to JSON");
        };
        stdin_payload.push(b'\n');
        let mut child = match spawn_judge(SpawnJudgeSpec {
            command: &judge.command,
            unit: &unit,
            sandbox: judge.sandbox,
            memory: runtime.judge_memory,
            bwrap: runtime.bwrap,
            run,
            package_directory: &package.directory,
            scratch,
            submission_dir,
            baton_dir,
            tmp: &tmp,
            home: &home,
            proxy_socket,
            judge_model: runtime.judge_model,
        }) {
            Ok(child) => child,
            Err(error) => {
                if let Some(proxy) = runtime.proxy {
                    proxy.end_judge_slot_invocation(slot, invocation_id);
                }
                return Err(error);
            }
        };
        let deadline = Instant::now().checked_add(Duration::from_secs(judge.time_limit_seconds));
        let abort_spawned = |child: &mut Child| {
            if let Some(mem) = runtime.judge_memory {
                mem.kill_unit(&unit);
            }
            let _ = group_kill(child.id());
            let _ = child.wait();
            if let Some(proxy) = runtime.proxy {
                proxy.end_judge_slot_invocation(slot, invocation_id);
            }
        };
        let stdin_thread = match child.stdin.take() {
            Some(mut stdin_pipe) => {
                match std::thread::Builder::new().spawn(move || {
                    let _ = stdin_pipe.write_all(&stdin_payload);
                    let _ = stdin_pipe.flush();
                }) {
                    Ok(handle) => Some(handle),
                    Err(error) => {
                        abort_spawned(&mut child);
                        return Err(format!("cannot start judge stdin writer thread: {error}"));
                    }
                }
            }
            None => None,
        };
        let Some(stdout_pipe) = child.stdout.take() else {
            abort_spawned(&mut child);
            if let Some(handle) = stdin_thread {
                let _ = handle.join();
            }
            return Err("judge stdout pipe was not captured".to_owned());
        };
        let Some(stderr_pipe) = child.stderr.take() else {
            abort_spawned(&mut child);
            if let Some(handle) = stdin_thread {
                let _ = handle.join();
            }
            return Err("judge stderr pipe was not captured".to_owned());
        };
        let stdout_thread = match std::thread::Builder::new().spawn(move || {
            read_last_nonempty_line_stream(stdout_pipe, JUDGE_VERDICT_LINE_BYTES_MAX)
        }) {
            Ok(handle) => handle,
            Err(error) => {
                abort_spawned(&mut child);
                if let Some(handle) = stdin_thread {
                    let _ = handle.join();
                }
                return Err(format!("cannot start judge stdout reader thread: {error}"));
            }
        };
        let stderr_thread = match std::thread::Builder::new()
            .spawn(move || drain_tail_note(stderr_pipe, TAIL_NOTE_BYTES_MAX))
        {
            Ok(handle) => handle,
            Err(error) => {
                abort_spawned(&mut child);
                if let Some(handle) = stdin_thread {
                    let _ = handle.join();
                }
                let _ = stdout_thread.join();
                return Err(format!("cannot start judge stderr reader thread: {error}"));
            }
        };
        Ok(Self {
            objective: package.manifest.objective.clone(),
            scratch: scratch.to_path_buf(),
            slot,
            invocation_id,
            child,
            stdin_thread,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            unit,
            memory: runtime.judge_memory.cloned(),
            time_limit_seconds: judge.time_limit_seconds,
            deadline,
            reaped: false,
        })
    }

    pub fn slot(&self) -> usize {
        self.slot
    }

    pub fn invocation_id(&self) -> u64 {
        self.invocation_id
    }

    fn join_pipes(&mut self) -> Result<(LastLine, String), String> {
        if let Some(handle) = self.stdin_thread.take() {
            let _ = handle.join();
        }
        let last_line = match self.stdout_thread.take() {
            Some(handle) => match handle.join() {
                Ok(res) => res?,
                Err(_) => return Err("judge stdout reader thread panicked".to_owned()),
            },
            None => LastLine::Empty,
        };
        let stderr = match self.stderr_thread.take() {
            Some(handle) => handle.join().unwrap_or_default(),
            None => String::new(),
        };
        Ok((last_line, stderr))
    }

    pub fn kill(&mut self, runtime: &JudgeRuntime<'_>) -> Result<(), String> {
        if self.reaped {
            return Ok(());
        }
        if let Some(memory) = runtime.judge_memory.or(self.memory.as_ref()) {
            memory.kill_unit(&self.unit);
        }
        let kill_res = group_kill(self.child.id());
        let wait_res = self
            .child
            .wait()
            .map_err(|error| format!("cannot wait for the judge: {error}"));
        if let Some(proxy) = runtime.proxy {
            proxy.end_judge_slot_invocation(self.slot, self.invocation_id);
        }
        if let Some(handle) = self.stdin_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
        let clean_res = remove_dir_all_safe(&self.scratch);
        self.reaped = true;
        kill_res?;
        wait_res?;
        clean_res
    }

    pub fn poll(&mut self, runtime: &JudgeRuntime<'_>) -> Result<Option<Outcome>, String> {
        let waited = self
            .child
            .try_wait()
            .map_err(|error| format!("cannot wait for the judge: {error}"))?;
        let mut raw_outcome = match waited {
            Some(status) => {
                if let Some(memory) = runtime.judge_memory.or(self.memory.as_ref()) {
                    memory.kill_unit(&self.unit);
                }
                let _ = group_kill(self.child.id());
                if let Some(proxy) = runtime.proxy {
                    proxy.end_judge_slot_invocation(self.slot, self.invocation_id);
                }
                let (last_line, stderr) = self.join_pipes()?;
                if status.success() {
                    match last_line {
                        LastLine::Empty => stdout_outcome("", &self.objective),
                        LastLine::Line(line) => stdout_outcome(&line, &self.objective),
                        LastLine::TooLong => Outcome::Settled(judge_fault(
                            FaultKind::InvalidOutput,
                            format!(
                                "the judge's last stdout line exceeds {JUDGE_VERDICT_LINE_BYTES_MAX} bytes; print a single JSON verdict line under 1 MiB"
                            ),
                        )),
                    }
                } else if status.code() == Some(3) {
                    let last_stderr_line =
                        stderr.lines().map(str::trim).rfind(|line| !line.is_empty());
                    let message = match last_stderr_line {
                        Some(line) => line.to_owned(),
                        None => "upstream usage limit reached".to_owned(),
                    };
                    Outcome::UsageLimit(message)
                } else {
                    let how = status_description(status);
                    let stdout_tail = match &last_line {
                        LastLine::Line(line) if !line.trim().is_empty() => Some(line.trim()),
                        _ => None,
                    };
                    let message = match (stderr.is_empty(), stdout_tail) {
                        (true, None) => format!("the judge {how}"),
                        (false, None) => format!("the judge {how}: {stderr}"),
                        (true, Some(out)) => format!("the judge {how} (stdout: {out})"),
                        (false, Some(out)) => format!("the judge {how}: {stderr} (stdout: {out})"),
                    };
                    Outcome::Settled(judge_fault(FaultKind::JudgeError, message))
                }
            }
            None if self.deadline.is_none_or(|limit| Instant::now() < limit) => return Ok(None),
            None => {
                if let Some(memory) = runtime.judge_memory.or(self.memory.as_ref()) {
                    memory.kill_unit(&self.unit);
                }
                let _ = group_kill(self.child.id());
                let wait_res = self
                    .child
                    .wait()
                    .map_err(|error| format!("cannot wait for the judge: {error}"));
                if let Some(proxy) = runtime.proxy {
                    proxy.end_judge_slot_invocation(self.slot, self.invocation_id);
                }
                wait_res?;
                let _ = self.join_pipes();
                Outcome::Settled(judge_fault(
                    FaultKind::JudgeTimeout,
                    format!(
                        "the judge ran past its time limit of {} s (judge.time_limit_seconds in manifest.json)",
                        self.time_limit_seconds
                    ),
                ))
            }
        };
        let quota_error = runtime.proxy.and_then(|proxy| {
            proxy.take_judge_invocation_quota_error(self.slot, self.invocation_id)
        });
        if let Some(quota_msg) = quota_error {
            let clean = remove_dir_all_safe(&self.scratch);
            self.reaped = true;
            clean?;
            return Ok(Some(Outcome::UsageLimit(quota_msg)));
        }
        let metering_error = runtime.proxy.and_then(|proxy| {
            proxy.take_judge_invocation_metering_error(self.slot, self.invocation_id)
        });
        if let Some(meter_msg) = metering_error
            && matches!(
                raw_outcome,
                Outcome::Settled(Judgment::Valid { .. } | Judgment::Invalid { .. })
            )
        {
            raw_outcome = Outcome::Settled(judge_fault(FaultKind::JudgeError, meter_msg));
        }
        let spend = compute_invocation_spend_dollars(self.slot, self.invocation_id, runtime)?;
        if let Outcome::Settled(judgment) = raw_outcome {
            raw_outcome = Outcome::Settled(judgment.with_spend_dollars(spend));
        }
        let clean = remove_dir_all_safe(&self.scratch);
        self.reaped = true;
        clean?;
        Ok(Some(raw_outcome))
    }

    pub fn wait_interruptible(
        mut self,
        runtime: &JudgeRuntime<'_>,
        interrupted: &AtomicBool,
    ) -> Result<Outcome, String> {
        loop {
            if interrupted.load(Ordering::Relaxed) {
                let _ = self.kill(runtime);
                return Err("test-judge interrupted".to_owned());
            }
            match self.poll(runtime) {
                Ok(Some(outcome)) => return Ok(outcome),
                Ok(None) => std::thread::sleep(POLL_PAUSE),
                Err(error) => {
                    let _ = self.kill(runtime);
                    return Err(error);
                }
            }
        }
    }
}
