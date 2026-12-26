mod test_cli;
mod verdict;

use crate::config::{
    BATON_VARIABLE, BatonMode, CATALOG_FILE_NAME, FRONTIER_FILE_NAME, JUDGE_DIRECTORY_NAME,
    JUDGE_MODEL_VARIABLE, JUDGE_PROVIDER_VARIABLE, ModelSpec, Objective, PACKAGE_VARIABLE,
    PROXY_SOCKET_VARIABLE, Package, Prices, RECORD_FILE_NAME, REJECTED_FILE_NAME, RUN_VARIABLE,
    SUBMISSION_VARIABLE, SandboxMode, directory_create, files_copy, files_regular,
};
use crate::fs_safe::{file_write_atomic, remove_dir_all_safe};
use crate::proxy::{PROXY_SOCKET_INSIDE, Proxy};
use crate::results::{self, FaultKind, Judged, Score, Verdict};
use crate::sandbox::{
    BATON_INSIDE, Bind, Bwrap, Confinement, PACKAGE_INSIDE, ResourceLimit, SUBMISSION_INSIDE,
    next_scope_unit_name, package_binds_for_judge, spawn_host_shell_command,
};
use crate::session_dir::HOME_DIRECTORY_NAME;
use agent::kill_process_group as group_kill;
use serde::Serialize;
use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, ExitStatus, Stdio};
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
pub(crate) const TMP_DIRECTORY_NAME: &str = "tmp";
const SANDBOX_SHELL: &str = "/bin/sh";
const JUDGE_SCRIPT_NAME: &str = "judge.sh";
pub const MAX_JUDGE_ATTEMPTS: u8 = 3;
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
    Retry {
        feedback: String,
        spend_dollars: Option<f64>,
    },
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

pub(crate) struct BwrapScriptSpec<'a> {
    pub bwrap: &'a Bwrap,
    pub script_path: PathBuf,
    pub command: &'a str,
    pub binds: Vec<Bind>,
    pub tmp: &'a Path,
    pub workdir: &'a Path,
    pub env: &'a [(&'a str, &'a OsStr)],
    pub memory: Option<&'a ResourceLimit>,
    pub unit: &'a str,
    pub label: &'a str,
}

pub(crate) fn spawn_bwrap_shell_script(mut spec: BwrapScriptSpec<'_>) -> Result<Child, String> {
    let mut script = spec.command.to_owned();
    if !script.ends_with('\n') {
        script.push('\n');
    }
    file_write_atomic(&spec.script_path, script.as_bytes())?;
    spec.binds.push(Bind::read_only_mapped(
        spec.script_path,
        PathBuf::from(SANDBOX_STAGE_SCRIPT),
    ));
    let mut command = spec.bwrap.command(
        Confinement {
            binds: spec.binds,
            tmp: spec.tmp,
            workdir: spec.workdir,
            path_first: None,
        },
        spec.env,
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
        .map_err(|error| format!("cannot start {} with sh: {error}", spec.label))
}

pub(crate) struct PipedChild<T> {
    child: Child,
    pub(crate) scratch: PathBuf,
    unit: String,
    memory: Option<ResourceLimit>,
    stdin_thread: Option<JoinHandle<()>>,
    stdout_thread: Option<JoinHandle<Result<T, String>>>,
    stderr_thread: Option<JoinHandle<String>>,
    reaped: bool,
    cleaned: bool,
}

pub(crate) struct PipedChildSpec<F> {
    pub child: Child,
    pub unit: String,
    pub scratch: PathBuf,
    pub memory: Option<ResourceLimit>,
    pub stdin_payload: Vec<u8>,
    pub label: &'static str,
    pub stderr_max_bytes: usize,
    pub stdout_reader: F,
}

impl<T: Send + 'static> PipedChild<T> {
    pub(crate) fn start<F>(spec: PipedChildSpec<F>) -> Result<Self, String>
    where
        F: FnOnce(ChildStdout) -> Result<T, String> + Send + 'static,
    {
        let PipedChildSpec {
            child,
            unit,
            scratch,
            memory,
            stdin_payload,
            label,
            stderr_max_bytes,
            stdout_reader,
        } = spec;
        let mut proc = Self {
            child,
            scratch,
            unit,
            memory,
            stdin_thread: None,
            stdout_thread: None,
            stderr_thread: None,
            reaped: false,
            cleaned: false,
        };
        let Some(mut stdin_pipe) = proc.child.stdin.take() else {
            unreachable!("{label} stdin pipe was configured with Stdio::piped");
        };
        proc.stdin_thread = Some(
            std::thread::Builder::new()
                .spawn(move || {
                    let _ = stdin_pipe.write_all(&stdin_payload);
                })
                .map_err(|error| format!("cannot start {label} stdin writer thread: {error}"))?,
        );
        let Some(stdout_pipe) = proc.child.stdout.take() else {
            unreachable!("{label} stdout pipe was configured with Stdio::piped");
        };
        proc.stdout_thread = Some(
            std::thread::Builder::new()
                .spawn(move || stdout_reader(stdout_pipe))
                .map_err(|error| format!("cannot start {label} stdout reader thread: {error}"))?,
        );
        let Some(stderr_pipe) = proc.child.stderr.take() else {
            unreachable!("{label} stderr pipe was configured with Stdio::piped");
        };
        proc.stderr_thread = Some(
            std::thread::Builder::new()
                .spawn(move || drain_tail_note(stderr_pipe, stderr_max_bytes))
                .map_err(|error| format!("cannot start {label} stderr reader thread: {error}"))?,
        );
        Ok(proc)
    }
}

impl<T> PipedChild<T> {
    pub(crate) fn is_reaped(&self) -> bool {
        self.reaped
    }

    pub(crate) fn try_wait(&mut self, label: &str) -> Result<Option<ExitStatus>, String> {
        let status = self
            .child
            .try_wait()
            .map_err(|error| format!("cannot wait for {label}: {error}"))?;
        if status.is_some() {
            self.reaped = true;
        }
        Ok(status)
    }

    pub(crate) fn kill_unit(&self) {
        if let Some(memory) = self.memory.as_ref() {
            memory.kill_unit(&self.unit);
        }
    }

    pub(crate) fn kill_and_wait(
        &mut self,
        label: &str,
    ) -> (Result<(), String>, Result<(), String>) {
        if self.reaped {
            return (Ok(()), Ok(()));
        }
        self.kill_unit();
        let kill_res = group_kill(self.child.id());
        let wait_res = self
            .child
            .wait()
            .map(|_| ())
            .map_err(|error| format!("cannot wait for {label}: {error}"));
        self.reaped = true;
        (kill_res, wait_res)
    }

    pub(crate) fn join_all_threads(&mut self) {
        if let Some(handle) = self.stdin_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }

    pub(crate) fn join_pipes(&mut self, label: &str) -> (Result<T, String>, String) {
        if let Some(handle) = self.stdin_thread.take() {
            let _ = handle.join();
        }
        let Some(stdout_handle) = self.stdout_thread.take() else {
            unreachable!("{label} stdout reader thread already joined");
        };
        let stdout_res = match stdout_handle.join() {
            Ok(res) => res,
            Err(_) => Err(format!("{label} stdout reader thread panicked")),
        };
        let stderr = match self.stderr_thread.take() {
            Some(handle) => handle.join().unwrap_or_default(),
            None => String::new(),
        };
        (stdout_res, stderr)
    }

    pub(crate) fn clean_scratch(&mut self) -> Result<(), String> {
        if self.cleaned {
            return Ok(());
        }
        let res = remove_dir_all_safe(&self.scratch);
        if res.is_ok() {
            self.cleaned = true;
        }
        res
    }
}

impl<T> Drop for PipedChild<T> {
    fn drop(&mut self) {
        let _ = self.kill_and_wait("child");
        self.join_all_threads();
        let _ = self.clean_scratch();
    }
}

pub struct Judging {
    objective: Objective,
    slot: usize,
    invocation_id: u64,
    process: PipedChild<LastLine>,
    time_limit_seconds: u64,
    deadline: Instant,
    proxy_ended: bool,
}

pub(crate) fn status_description(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exited with status {code}"),
        (None, Some(signal)) => format!("was ended by signal {signal}"),
        (None, None) => unreachable!("a process ends with a code or a signal"),
    }
}

pub(crate) fn drain_tail_note<R: Read>(mut reader: R, max_bytes: usize) -> String {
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
            let mut binds = package_binds_for_judge(spec.package_directory)?;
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
            spawn_bwrap_shell_script(BwrapScriptSpec {
                bwrap,
                script_path: spec.scratch.join(JUDGE_SCRIPT_NAME),
                command: spec.command,
                binds,
                tmp: spec.tmp,
                workdir: Path::new(SUBMISSION_INSIDE),
                env: &env,
                memory: spec.memory,
                unit: spec.unit,
                label: "the judge",
            })?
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
        let child = match spawn_judge(SpawnJudgeSpec {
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
        let Some(deadline) =
            Instant::now().checked_add(Duration::from_secs(judge.time_limit_seconds))
        else {
            unreachable!("validated judge time_limit_seconds fits in Instant");
        };
        let process = match PipedChild::start(PipedChildSpec {
            child,
            unit,
            scratch: scratch.to_path_buf(),
            memory: runtime.judge_memory.cloned(),
            stdin_payload,
            label: "judge",
            stderr_max_bytes: TAIL_NOTE_BYTES_MAX,
            stdout_reader: |stdout_pipe| {
                read_last_nonempty_line_stream(stdout_pipe, JUDGE_VERDICT_LINE_BYTES_MAX)
            },
        }) {
            Ok(process) => process,
            Err(error) => {
                if let Some(proxy) = runtime.proxy {
                    proxy.end_judge_slot_invocation(slot, invocation_id);
                }
                return Err(error);
            }
        };
        Ok(Self {
            objective: package.manifest.objective.clone(),
            slot,
            invocation_id,
            process,
            time_limit_seconds: judge.time_limit_seconds,
            deadline,
            proxy_ended: false,
        })
    }

    pub fn slot(&self) -> usize {
        self.slot
    }

    fn end_proxy(&mut self, proxy: Option<&Proxy>) {
        if !self.proxy_ended
            && let Some(proxy) = proxy
        {
            proxy.end_judge_slot_invocation(self.slot, self.invocation_id);
            self.proxy_ended = true;
        }
    }

    pub fn kill(&mut self, proxy: Option<&Proxy>) -> Result<(), String> {
        let (kill_res, wait_res) = self.process.kill_and_wait("the judge");
        self.end_proxy(proxy);
        self.process.join_all_threads();
        let clean_res = self.process.clean_scratch();
        kill_res?;
        wait_res?;
        clean_res
    }

    pub fn poll(&mut self, runtime: &JudgeRuntime<'_>) -> Result<Option<Outcome>, String> {
        let waited = self.process.try_wait("the judge")?;
        let mut raw_outcome = match waited {
            Some(status) => {
                self.process.kill_unit();
                self.end_proxy(runtime.proxy);
                let (stdout_res, stderr) = self.process.join_pipes("judge");
                let last_line = stdout_res?;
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
            None if Instant::now() < self.deadline => return Ok(None),
            None => {
                let (_, wait_res) = self.process.kill_and_wait("the judge");
                self.end_proxy(runtime.proxy);
                wait_res?;
                self.process.join_all_threads();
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
            self.process.clean_scratch()?;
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
        raw_outcome = match raw_outcome {
            Outcome::Settled(judgment) => Outcome::Settled(judgment.with_spend_dollars(spend)),
            Outcome::Retry { feedback, .. } => Outcome::Retry {
                feedback,
                spend_dollars: spend,
            },
            other => other,
        };
        self.process.clean_scratch()?;
        Ok(Some(raw_outcome))
    }

    pub fn wait_interruptible(
        mut self,
        runtime: &JudgeRuntime<'_>,
        interrupted: &AtomicBool,
    ) -> Result<Outcome, String> {
        loop {
            if interrupted.load(Ordering::Relaxed) {
                let _ = self.kill(runtime.proxy);
                return Err("judge interrupted".to_owned());
            }
            match self.poll(runtime) {
                Ok(Some(outcome)) => return Ok(outcome),
                Ok(None) => std::thread::sleep(POLL_PAUSE),
                Err(error) => {
                    let _ = self.kill(runtime.proxy);
                    return Err(error);
                }
            }
        }
    }
}

pub(crate) fn check_reserved_single_direction_filename(
    name: &str,
    dir: Option<&Path>,
) -> Result<(), String> {
    let label = match name {
        RECORD_FILE_NAME => "record",
        REJECTED_FILE_NAME => "rejected",
        _ => return Ok(()),
    };
    Err(match dir {
        Some(dir) => format!(
            "{} cannot contain {name} on a single-direction package because {name} is reserved for {label} metadata; rename that file",
            dir.display()
        ),
        None => format!(
            "file name {name:?} is reserved for {label} metadata on single-direction packages; rename that file"
        ),
    })
}

pub(crate) fn prepare_empty_baton_dir(
    baton_dir: &Path,
    objective: &Objective,
) -> Result<(), String> {
    directory_create(baton_dir)?;
    file_write_atomic(&baton_dir.join(REJECTED_FILE_NAME), b"[]\n")?;
    match objective {
        Objective::SingleDirection { .. } => {}
        Objective::ParetoFrontier { .. } => {
            file_write_atomic(&baton_dir.join(FRONTIER_FILE_NAME), b"[]\n")?;
        }
        Objective::Catalog { .. } => {
            file_write_atomic(&baton_dir.join(CATALOG_FILE_NAME), b"[]\n")?;
        }
    }
    Ok(())
}

pub(crate) fn settle_judgment(
    results: &[Judged],
    number: u64,
    author_agent: Option<u32>,
    baton_mode: BatonMode,
    objective: &Objective,
    judgment: Judgment,
) -> Judgment {
    let spend_dollars = judgment.spend_dollars();
    if let Judgment::Valid {
        score, withdraws, ..
    } = &judgment
    {
        if let Err(why) = results::withdrawable(results, number, withdraws) {
            return withdraws_wrong(&why, spend_dollars);
        }
        if matches!(objective, Objective::Catalog { rank: None })
            && let Score::Finding { key, .. } = score
        {
            let existing = if baton_mode == BatonMode::Blind {
                author_agent.and_then(|agent| {
                    let visible = results::blind_visible_results(results, agent);
                    results::duplicate_key(visible.iter(), key, withdraws)
                })
            } else {
                results::duplicate_key(results.iter(), key, withdraws)
            };
            if let Some(existing) = existing {
                return duplicate_finding_for_mode(key, existing, baton_mode, spend_dollars);
            }
        }
    }
    judgment
}

pub(crate) fn evaluate_baseline_synchronously(
    run_or_scratch: &Path,
    package: &Package,
    staged_baseline: &Path,
    baton_dir: &Path,
    runtime: &JudgeRuntime<'_>,
    interrupted: &AtomicBool,
) -> Result<Judgment, String> {
    let mut raw_judgment = None;
    for attempt in 1..=MAX_JUDGE_ATTEMPTS {
        let input = JudgeInput {
            submission_id: 0,
            agent: None,
            role: None,
            leg: None,
        };
        let outcome = Judging::start(
            run_or_scratch,
            package,
            input,
            staged_baseline,
            baton_dir,
            0,
            runtime,
        )?
        .wait_interruptible(runtime, interrupted)?;
        match outcome {
            Outcome::Settled(judgment) => {
                raw_judgment = Some(judgment);
                break;
            }
            Outcome::Retry { feedback, .. } => {
                if attempt == MAX_JUDGE_ATTEMPTS {
                    raw_judgment = Some(Judgment::JudgeFault {
                        fault: FaultKind::JudgeError,
                        feedback: format!(
                            "judge requested retry {MAX_JUDGE_ATTEMPTS} times: {feedback}"
                        ),
                        spend_dollars: None,
                    });
                    break;
                }
            }
            Outcome::UsageLimit(detail) => {
                return Err(format!(
                    "the judge reached its usage limit on the package's baseline ({detail}); try again later"
                ));
            }
        }
    }
    let Some(raw_judgment) = raw_judgment else {
        unreachable!("baseline loop produces a judgment");
    };
    let settled = settle_judgment(
        &[],
        0,
        None,
        BatonMode::Observe,
        &package.manifest.objective,
        raw_judgment,
    );
    match &settled {
        Judgment::Valid { .. } => Ok(settled),
        Judgment::Invalid { code, feedback, .. } => {
            let suffix = code
                .as_deref()
                .map_or_else(String::new, |c| format!(" (code: {c})"));
            Err(format!(
                "the judge does not accept the package's baseline ({feedback}); fix {} or remove it{suffix}",
                package.baseline_directory().display(),
            ))
        }
        Judgment::JudgeFault {
            fault, feedback, ..
        } => Err(format!(
            "the judge faulted on the package's baseline ({feedback}); fix {} or the judge ({})",
            package.baseline_directory().display(),
            fault.as_str(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_safe::read_regular_nofollow;

    fn make_test_package(root: &Path, command: &str) -> (Package, PathBuf, PathBuf, PathBuf) {
        let pkg_dir = root.join("pkg");
        let run_dir = root.join("run");
        let sub_dir = root.join("sub");
        let baton_dir = root.join("baton");
        for dir in [&pkg_dir, &run_dir, &sub_dir, &baton_dir] {
            if let Err(err) = directory_create(dir) {
                panic!("create dir {}: {err}", dir.display());
            }
        }
        if let Err(err) = file_write_atomic(&pkg_dir.join("brief.md"), b"Test brief.\n") {
            panic!("write brief: {err}");
        }
        let manifest = serde_json::json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "sandbox": "none",
                "command": command,
                "time_limit_seconds": 30,
                "memory_bytes": 67_108_864,
            }
        });
        if let Err(err) = file_write_atomic(
            &pkg_dir.join("manifest.json"),
            manifest.to_string().as_bytes(),
        ) {
            panic!("write manifest: {err}");
        }
        if let Err(err) = file_write_atomic(&sub_dir.join("answer"), b"1\n") {
            panic!("write answer: {err}");
        }
        let package = match Package::read(&pkg_dir) {
            Ok(pkg) => pkg,
            Err(err) => panic!("read package: {err}"),
        };
        (package, run_dir, sub_dir, baton_dir)
    }

    #[test]
    fn poll_does_not_group_kill_after_reaping_exited_child() {
        let root = std::env::temp_dir().join(format!(
            "smenos-judge-bug111-{}-{}",
            std::process::id(),
            UNIT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = remove_dir_all_safe(&root);
        let cmd = r#"sh -c 'printf "%s\n" "$$" > "$1.tmp" && mv "$1.tmp" "$1"; until [ -e "$2" ]; do :; done; printf "survived\n" > "$3"' _ "$PACKAGE/grandchild.pid" "$PACKAGE/release" "$PACKAGE/after.txt" </dev/null >/dev/null 2>&1 &
until [ -e "$PACKAGE/grandchild.pid" ]; do :; done
printf '{"status":"valid","score":1}\n'
"#;
        let (package, run_dir, sub_dir, baton_dir) = make_test_package(&root, cmd);
        let runtime = JudgeRuntime {
            bwrap: None,
            proxy: None,
            judge_model: None,
            judge_prices: None,
            judge_memory: None,
        };
        let input = JudgeInput {
            submission_id: 1,
            agent: Some(1),
            role: None,
            leg: Some(1),
        };
        let mut judging =
            match Judging::start(&run_dir, &package, input, &sub_dir, &baton_dir, 0, &runtime) {
                Ok(j) => j,
                Err(err) => panic!("start judge: {err}"),
            };
        let outcome = loop {
            match judging.poll(&runtime) {
                Ok(Some(out)) => break out,
                Ok(None) => std::thread::yield_now(),
                Err(err) => panic!("poll judge: {err}"),
            }
        };
        assert!(matches!(outcome, Outcome::Settled(Judgment::Valid { .. })));
        let gpid_bytes = match read_regular_nofollow(&package.directory.join("grandchild.pid"), 64)
        {
            Ok(bytes) => bytes,
            Err(err) => panic!("read grandchild.pid: {err}"),
        };
        let gpid = String::from_utf8_lossy(&gpid_bytes).trim().to_owned();
        if let Err(err) = file_write_atomic(&package.directory.join("release"), b"go\n") {
            panic!("write release marker: {err}");
        }
        let proc_dir = PathBuf::from(format!("/proc/{gpid}"));
        let deadline = Instant::now() + Duration::from_secs(5);
        while proc_dir.exists() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        let after = read_regular_nofollow(&package.directory.join("after.txt"), 64).ok();
        let _ = remove_dir_all_safe(&root);
        assert_eq!(
            after.as_deref(),
            Some(&b"survived\n"[..]),
            "poll must not send group_kill using a reaped PID"
        );
    }

    #[test]
    fn wait_interruptible_reports_neutral_judge_interrupted_error() {
        let root = std::env::temp_dir().join(format!(
            "smenos-judge-bug110-{}-{}",
            std::process::id(),
            UNIT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = remove_dir_all_safe(&root);
        let (package, run_dir, sub_dir, baton_dir) =
            make_test_package(&root, r#"printf '{"status":"valid","score":1}\n'"#);
        let runtime = JudgeRuntime {
            bwrap: None,
            proxy: None,
            judge_model: None,
            judge_prices: None,
            judge_memory: None,
        };
        let input = JudgeInput {
            submission_id: 1,
            agent: None,
            role: None,
            leg: None,
        };
        let judging =
            match Judging::start(&run_dir, &package, input, &sub_dir, &baton_dir, 0, &runtime) {
                Ok(j) => j,
                Err(err) => panic!("start judge: {err}"),
            };
        let interrupted = AtomicBool::new(true);
        let err = match judging.wait_interruptible(&runtime, &interrupted) {
            Ok(out) => panic!("expected interrupt error, got {out:?}"),
            Err(err) => err,
        };
        let _ = remove_dir_all_safe(&root);
        assert_eq!(err, "judge interrupted");
    }
}
