mod test_cli;
mod verdict;

use crate::config::{
    COMMIT_DELTA_VARIABLE, DEFAULT_JUDGE_PROXY_ENDPOINT, JUDGE_DIRECTORY_NAME, JUDGMENT_VARIABLE,
    Objective, PACKAGE_VARIABLE, PREFLIGHT_VARIABLE, PROXY_SOCKET_VARIABLE, PROXY_SOCKETS_VARIABLE,
    Package, RESULTS_DIRECTORY_NAME, RESULTS_VARIABLE, RUN_VARIABLE, SUBMISSION_VARIABLE,
    SandboxMode, directory_create, files_copy, judge_proxy_env_var, scrub_proxy_env,
};
use crate::fs_safe::{open_regular_nofollow, remove_dir_all_safe};
use crate::proxy::{JUDGE_PROXY_DIR_INSIDE, judge_proxy_socket_inside};
use crate::results::{FailureReason, Score, Verdict};
use crate::sandbox::{Access, Bind, Bwrap, Confinement, MemoryLimit, PACKAGE_INSIDE};
use agent::kill_process_group as group_kill;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{File, Permissions};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
pub use test_cli::test_judge_cli;
use verdict::{
    JUDGE_VERDICT_LINE_BYTES_MAX, LastLine, PREFLIGHT_VERDICT_LINE_BYTES_MAX, invalid,
    read_last_nonempty_line, stdout_judgment,
};
pub use verdict::{combine_recheck_spend, duplicate_finding, withdraws_wrong};

pub const POLL_PAUSE: Duration = Duration::from_millis(20);
const WORK_DIRECTORY_NAME: &str = "work";
const TMP_DIRECTORY_NAME: &str = "tmp";
const HOME_DIRECTORY_NAME: &str = "home";
const RECHECK_WORK_DIRECTORY_NAME: &str = "recheck-work";
const RECHECK_TMP_DIRECTORY_NAME: &str = "recheck-tmp";
const RECHECK_HOME_DIRECTORY_NAME: &str = "recheck-home";
const PREFLIGHT_DIRECTORY_PREFIX: &str = "preflight-";
const SHELL: &str = "sh";
const SANDBOX_SHELL: &str = "/bin/sh";
const PREFLIGHT_SCRIPT_NAME: &str = "preflight.sh";
const JUDGE_SCRIPT_NAME: &str = "judge.sh";
const RECHECK_SCRIPT_NAME: &str = "recheck.sh";
const SANDBOX_STAGE_SCRIPT: &str = "/run/smenos-stage.sh";
const RECHECK_DIR_INSIDE: &str = "/run/smenos-recheck";
const RECHECK_JUDGMENT_INSIDE: &str = "/run/smenos-recheck/judgment.json";
const RECHECK_DELTA_INSIDE: &str = "/run/smenos-recheck/delta.json";
const RESULTS_INSIDE: &str = "/results";
pub(super) const JUDGE_BWRAP_RESERVED_PATHS: [&str; 6] = [
    RESULTS_INSIDE,
    JUDGE_PROXY_DIR_INSIDE,
    SANDBOX_STAGE_SCRIPT,
    RECHECK_DIR_INSIDE,
    "/dev",
    "/proc",
];
const STDOUT_FILE_NAME: &str = "stdout";
const STDERR_FILE_NAME: &str = "stderr";
const PREFLIGHT_STDOUT_FILE_NAME: &str = "preflight.stdout";
const PREFLIGHT_STDERR_FILE_NAME: &str = "preflight.stderr";
const RECHECK_STDOUT_FILE_NAME: &str = "recheck.stdout";
const RECHECK_STDERR_FILE_NAME: &str = "recheck.stderr";
const RECHECK_JUDGMENT_FILE_NAME: &str = "judgment.json";
const RECHECK_DELTA_FILE_NAME: &str = "delta.json";
const TAIL_NOTE_BYTES_MAX: usize = 4096;
const OWNER_READ_MODE: u32 = 0o400;
const JUDGE_USAGE_LIMIT_STATUS: i32 = 3;

static UNIT_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_unit_name() -> String {
    let seq = UNIT_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("smenos-judge-{}-{seq}.scope", std::process::id())
}

pub struct Judgment {
    pub verdict: Verdict,
    pub withdraws: Vec<u64>,
    pub spend_dollars: Option<f64>,
}

impl Judgment {
    pub fn allows_recheck(&self) -> bool {
        matches!(self.verdict, Verdict::Valid { .. })
    }

    pub fn to_recheck_json(&self) -> Value {
        assert!(
            self.allows_recheck(),
            "only recheckable judgments are serialized for recheck"
        );
        let value = match &self.verdict {
            Verdict::Valid { score, notes } => match score {
                Score::Measure { measure } => json!({
                    "valid": true,
                    "measure": measure,
                    "notes": notes,
                    "withdraws": self.withdraws,
                }),
                Score::Metrics { metrics } => json!({
                    "valid": true,
                    "metrics": metrics,
                    "notes": notes,
                    "withdraws": self.withdraws,
                }),
                Score::Finding { dedup_key, tags } => json!({
                    "valid": true,
                    "dedup_key": dedup_key,
                    "tags": tags,
                    "notes": notes,
                    "withdraws": self.withdraws,
                }),
            },
            Verdict::Invalid { .. } | Verdict::Withdrawn { .. } | Verdict::Retracted { .. } => {
                unreachable!("validated recheckable judgment")
            }
        };
        assert!(
            value.get("spend_dollars").is_none(),
            "recheck judgment JSON must omit spend_dollars"
        );
        value
    }
}

#[derive(Serialize)]
pub struct WithdrawnDelta {
    pub number: u64,
    pub withdrawn_by: u64,
}

#[derive(Serialize)]
pub struct CommitDelta {
    pub snapshot_version: u64,
    pub current_version: u64,
    pub committed: Vec<Value>,
    pub withdrawn: Vec<WithdrawnDelta>,
}

pub struct RecheckScratch {
    scratch: PathBuf,
}

impl RecheckScratch {
    pub fn cleanup(self) -> Result<(), String> {
        remove_dir_all_safe(&self.scratch)
    }
}

pub enum Outcome {
    Judged(Judgment),
    UsageLimit(Option<String>),
}

pub enum JudgingOutcome {
    Judged {
        judgment: Judgment,
        recheck_scratch: Option<RecheckScratch>,
    },
    UsageLimit(Option<String>),
}

pub enum PreflightOutcome {
    Passed,
    Rejected(Judgment),
}

pub struct JudgeRuntime<'a> {
    pub bwrap: Option<&'a Bwrap>,
    pub judge_proxy_sockets: Option<&'a BTreeMap<String, PathBuf>>,
    pub judge_memory: &'a MemoryLimit,
    pub preflight_memory: Option<&'a MemoryLimit>,
    pub recheck_memory: Option<&'a MemoryLimit>,
}

pub struct Judging {
    objective: Objective,
    scratch: PathBuf,
    keep_recheck_scratch: bool,
    child: Child,
    unit: String,
    time_limit_seconds: u64,
    deadline: Option<Instant>,
}

pub struct Preflighting {
    scratch: PathBuf,
    child: Child,
    unit: String,
    time_limit_seconds: u64,
    deadline: Instant,
}

pub struct Rechecking {
    objective: Objective,
    scratch: PathBuf,
    child: Child,
    unit: String,
    time_limit_seconds: u64,
    deadline: Option<Instant>,
}

fn status_description(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exited with status {code}"),
        (None, Some(signal)) => format!("was ended by signal {signal}"),
        (None, None) => unreachable!("a process ends with a code or a signal"),
    }
}

fn read_tail_note(path: &Path) -> Result<String, String> {
    let mut file = open_regular_nofollow(path)?;
    let length = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?
        .len();
    let max_bytes = TAIL_NOTE_BYTES_MAX as u64;
    if length > max_bytes {
        file.seek(SeekFrom::End(-(TAIL_NOTE_BYTES_MAX as i64)))
            .map_err(|error| format!("cannot seek {}: {error}", path.display()))?;
    }
    let mut buf = Vec::new();
    file.take(max_bytes)
        .read_to_end(&mut buf)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    Ok(String::from_utf8_lossy(&buf)
        .replace('\0', " ")
        .trim()
        .to_owned())
}

struct SpawnSpec<'a> {
    command: &'a str,
    script_name: &'a str,
    unit: &'a str,
    sandbox: SandboxMode,
    memory: &'a MemoryLimit,
    bwrap: Option<&'a Bwrap>,
    package_directory: &'a Path,
    scratch: &'a Path,
    work: &'a Path,
    work_access: Access,
    tmp: &'a Path,
    home: &'a Path,
    run_env: Option<&'a Path>,
    results_dir: Option<&'a Path>,
    proxy_sockets: Option<&'a BTreeMap<String, PathBuf>>,
    number: u64,
    is_preflight: bool,
    recheck_inputs: Option<(&'a Path, &'a Path)>,
    stdout_path: &'a Path,
    stderr_path: &'a Path,
}

fn spawn_stage(spec: SpawnSpec<'_>) -> Result<Child, String> {
    if spec.is_preflight {
        assert!(
            spec.proxy_sockets.is_none(),
            "preflight never receives judge_proxy sockets"
        );
        assert!(
            spec.run_env.is_none(),
            "preflight never receives SMENOS_RUN"
        );
        assert!(
            spec.recheck_inputs.is_none(),
            "preflight never receives recheck inputs"
        );
        assert!(
            spec.work_access == Access::ReadOnly,
            "preflight mounts its staged submission directory read-only"
        );
    }
    let submission_value = spec.number.to_string();
    let script_path = spec.scratch.join(spec.script_name);
    let mut script = spec.command.to_owned();
    if !script.ends_with('\n') {
        script.push('\n');
    }
    std::fs::write(&script_path, script.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", script_path.display()))?;
    let mut command = match spec.sandbox {
        SandboxMode::None => {
            assert!(
                spec.proxy_sockets.is_none(),
                "judge_proxy sockets require sandbox bwrap"
            );
            let mut command = spec
                .memory
                .command_in_unit(Path::new(SHELL), Some(spec.unit));
            command
                .arg(format!("../{}", spec.script_name))
                .env(PACKAGE_VARIABLE, spec.package_directory)
                .env(SUBMISSION_VARIABLE, &submission_value)
                .current_dir(spec.work);
            scrub_proxy_env(&mut command);
            if spec.is_preflight {
                command.env(PREFLIGHT_VARIABLE, "1");
            } else {
                command.env_remove(PREFLIGHT_VARIABLE);
            }
            match spec.run_env {
                Some(run) => {
                    command.env(RUN_VARIABLE, run);
                }
                None => {
                    command.env_remove(RUN_VARIABLE);
                }
            }
            match spec.results_dir {
                Some(results) => {
                    command.env(RESULTS_VARIABLE, results);
                }
                None => {
                    command.env_remove(RESULTS_VARIABLE);
                }
            }
            match spec.recheck_inputs {
                Some((judgment_path, delta_path)) => {
                    command
                        .env(JUDGMENT_VARIABLE, judgment_path)
                        .env(COMMIT_DELTA_VARIABLE, delta_path);
                }
                None => {
                    command
                        .env_remove(JUDGMENT_VARIABLE)
                        .env_remove(COMMIT_DELTA_VARIABLE);
                }
            }
            command
        }
        SandboxMode::Bwrap => {
            let Some(bwrap) = spec.bwrap else {
                unreachable!("bwrap was probed for sandboxed judge stages");
            };
            directory_create(spec.tmp)?;
            directory_create(spec.home)?;
            let work_bind = match spec.work_access {
                Access::ReadOnly => Bind::read_only(spec.work.to_path_buf()),
                Access::ReadWrite => Bind::read_write(spec.work.to_path_buf()),
            };
            let mut binds = vec![
                Bind::package_read_only(spec.package_directory.to_path_buf()),
                Bind::read_only_mapped(script_path, PathBuf::from(SANDBOX_STAGE_SCRIPT)),
                work_bind,
                Bind::read_write(spec.home.to_path_buf()),
            ];
            let mut env: Vec<(&str, &OsStr)> = vec![
                ("HOME", spec.home.as_os_str()),
                (PACKAGE_VARIABLE, OsStr::new(PACKAGE_INSIDE)),
                (SUBMISSION_VARIABLE, OsStr::new(&submission_value)),
            ];
            if spec.is_preflight {
                env.push((PREFLIGHT_VARIABLE, OsStr::new("1")));
            }
            if let Some(results) = spec.results_dir {
                binds.push(Bind::read_only_mapped(
                    results.to_path_buf(),
                    PathBuf::from(RESULTS_INSIDE),
                ));
                env.push((RESULTS_VARIABLE, OsStr::new(RESULTS_INSIDE)));
            }
            let mut owned_env: Vec<(String, String)> = Vec::new();
            if let Some(proxy_sockets) = spec.proxy_sockets {
                assert!(
                    !proxy_sockets.is_empty(),
                    "configured judge_proxy has at least one endpoint"
                );
                let mut inside_map: BTreeMap<&str, String> = BTreeMap::new();
                for (name, host_socket) in proxy_sockets {
                    let inside = judge_proxy_socket_inside(name);
                    binds.push(Bind::read_only_mapped(
                        host_socket.clone(),
                        PathBuf::from(&inside),
                    ));
                    owned_env.push((judge_proxy_env_var(name), inside.clone()));
                    inside_map.insert(name.as_str(), inside);
                }
                let Ok(sockets_json) = serde_json::to_string(&inside_map) else {
                    unreachable!("judge proxy socket map serializes to JSON");
                };
                owned_env.push((PROXY_SOCKETS_VARIABLE.to_owned(), sockets_json));
                let default_inside = if inside_map.len() == 1 {
                    inside_map.values().next().cloned()
                } else {
                    inside_map.get(DEFAULT_JUDGE_PROXY_ENDPOINT).cloned()
                };
                if let Some(inside) = default_inside {
                    owned_env.push((PROXY_SOCKET_VARIABLE.to_owned(), inside));
                }
            }
            for (key, value) in &owned_env {
                env.push((key.as_str(), OsStr::new(value.as_str())));
            }
            if let Some((judgment_path, delta_path)) = spec.recheck_inputs {
                binds.push(Bind::read_only_mapped(
                    judgment_path.to_path_buf(),
                    PathBuf::from(RECHECK_JUDGMENT_INSIDE),
                ));
                binds.push(Bind::read_only_mapped(
                    delta_path.to_path_buf(),
                    PathBuf::from(RECHECK_DELTA_INSIDE),
                ));
                env.push((JUDGMENT_VARIABLE, OsStr::new(RECHECK_JUDGMENT_INSIDE)));
                env.push((COMMIT_DELTA_VARIABLE, OsStr::new(RECHECK_DELTA_INSIDE)));
            }
            bwrap.command(
                Confinement {
                    binds,
                    tmp: spec.tmp,
                    workdir: spec.work,
                    path_first: None,
                },
                &env,
                Some(spec.memory),
                Some(spec.unit),
                Path::new(SANDBOX_SHELL),
                &[OsStr::new(SANDBOX_STAGE_SCRIPT)],
            )?
        }
    };
    let stdout = File::create(spec.stdout_path)
        .map_err(|error| format!("cannot create {}: {error}", spec.stdout_path.display()))?;
    let stderr = File::create(spec.stderr_path)
        .map_err(|error| format!("cannot create {}: {error}", spec.stderr_path.display()))?;
    command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .map_err(|error| format!("cannot start the judge with sh: {error}"))
}

fn preflight_notes(
    status: ExitStatus,
    stdout_path: &Path,
    stderr_path: &Path,
) -> Result<String, String> {
    if status.code().is_some()
        && let LastLine::Line(line) =
            read_last_nonempty_line(stdout_path, PREFLIGHT_VERDICT_LINE_BYTES_MAX)?
        && let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&line)
        && let Some(notes) = object.get("notes").and_then(Value::as_str)
    {
        let trimmed = notes.replace('\0', " ").trim().to_owned();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }
    let stderr = read_tail_note(stderr_path)?;
    let detail = if !stderr.is_empty() {
        stderr
    } else {
        read_tail_note(stdout_path)?
    };
    let how = status_description(status);
    if detail.is_empty() {
        Ok(format!("the preflight stage {how}"))
    } else {
        Ok(format!("the preflight stage {how}: {detail}"))
    }
}

fn parse_stage_outcome(
    stage_label: &str,
    status: ExitStatus,
    stdout_path: &Path,
    stderr_path: &Path,
    objective: &Objective,
) -> Result<Outcome, String> {
    if status.success() {
        return match read_last_nonempty_line(stdout_path, JUDGE_VERDICT_LINE_BYTES_MAX)? {
            LastLine::Empty => Ok(Outcome::Judged(stdout_judgment("", objective))),
            LastLine::Line(line) => Ok(Outcome::Judged(stdout_judgment(&line, objective))),
            LastLine::TooLong => Ok(Outcome::Judged(invalid(
                FailureReason::JudgeError,
                format!(
                    "the {stage_label}'s last stdout line exceeds {JUDGE_VERDICT_LINE_BYTES_MAX} bytes; print a single JSON verdict line under 1 MiB"
                ),
            ))),
        };
    }
    let stderr = read_tail_note(stderr_path)?;
    if status.code() == Some(JUDGE_USAGE_LIMIT_STATUS) {
        let last_line = stderr
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .map(str::to_owned);
        return Ok(Outcome::UsageLimit(last_line));
    }
    let how = status_description(status);
    Ok(Outcome::Judged(invalid(
        FailureReason::JudgeError,
        format!("the {stage_label} {how}: {stderr}"),
    )))
}

fn write_readonly_json(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let Ok(mut line) = serde_json::to_string(value) else {
        unreachable!("recheck metadata serializes");
    };
    line.push('\n');
    std::fs::write(path, line.as_bytes())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    std::fs::set_permissions(path, Permissions::from_mode(OWNER_READ_MODE))
        .map_err(|error| format!("cannot chmod {}: {error}", path.display()))
}

impl Judging {
    pub fn start(
        run: &Path,
        package: &Package,
        number: u64,
        files_directory: &Path,
        files: &[String],
        keep_recheck_scratch: bool,
        runtime: &JudgeRuntime<'_>,
    ) -> Result<Self, String> {
        let scratch = run.join(JUDGE_DIRECTORY_NAME).join(number.to_string());
        assert!(!scratch.exists(), "submission {number} is judged once");
        directory_create(&scratch)?;
        match Self::start_in_scratch(
            run,
            package,
            number,
            files_directory,
            files,
            &scratch,
            keep_recheck_scratch,
            runtime,
        ) {
            Ok(judging) => Ok(judging),
            Err(error) => {
                let _ = remove_dir_all_safe(&scratch);
                Err(error)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_in_scratch(
        run: &Path,
        package: &Package,
        number: u64,
        files_directory: &Path,
        files: &[String],
        scratch: &Path,
        keep_recheck_scratch: bool,
        runtime: &JudgeRuntime<'_>,
    ) -> Result<Self, String> {
        let judge = &package.judge;
        let work = scratch.join(WORK_DIRECTORY_NAME);
        let tmp = scratch.join(TMP_DIRECTORY_NAME);
        let home = scratch.join(HOME_DIRECTORY_NAME);
        directory_create(&work)?;
        files_copy(files_directory, files, &work)?;
        let stdout_path = scratch.join(STDOUT_FILE_NAME);
        let stderr_path = scratch.join(STDERR_FILE_NAME);
        let unit = next_unit_name();
        let results_path = run.join(RESULTS_DIRECTORY_NAME);
        let results_dir = match judge.sandbox {
            SandboxMode::None => Some(results_path.as_path()),
            SandboxMode::Bwrap => judge.mount_results.then_some(results_path.as_path()),
        };
        let proxy_sockets = match judge.sandbox {
            SandboxMode::None => {
                assert!(
                    runtime.judge_proxy_sockets.is_none(),
                    "judge_proxy requires judge sandbox bwrap"
                );
                None
            }
            SandboxMode::Bwrap => runtime.judge_proxy_sockets,
        };
        let child = spawn_stage(SpawnSpec {
            command: &judge.command,
            script_name: JUDGE_SCRIPT_NAME,
            unit: &unit,
            sandbox: judge.sandbox,
            memory: runtime.judge_memory,
            bwrap: runtime.bwrap,
            package_directory: &package.directory,
            scratch,
            work: &work,
            work_access: Access::ReadWrite,
            tmp: &tmp,
            home: &home,
            run_env: Some(run),
            results_dir,
            proxy_sockets,
            number,
            is_preflight: false,
            recheck_inputs: None,
            stdout_path: &stdout_path,
            stderr_path: &stderr_path,
        })?;
        Ok(Self {
            objective: judge.objective.clone(),
            scratch: scratch.to_path_buf(),
            keep_recheck_scratch,
            child,
            unit,
            time_limit_seconds: judge.time_limit_seconds,
            deadline: Instant::now().checked_add(Duration::from_secs(judge.time_limit_seconds)),
        })
    }

    pub fn kill(&mut self, runtime: &JudgeRuntime<'_>) -> Result<(), String> {
        runtime.judge_memory.kill_unit(&self.unit);
        group_kill(self.child.id())?;
        self.child
            .wait()
            .map_err(|error| format!("cannot wait for the judge: {error}"))?;
        remove_dir_all_safe(&self.scratch)
    }

    pub fn poll(&mut self, runtime: &JudgeRuntime<'_>) -> Result<Option<JudgingOutcome>, String> {
        let waited = self
            .child
            .try_wait()
            .map_err(|error| format!("cannot wait for the judge: {error}"))?;
        let outcome = match waited {
            Some(status) => {
                runtime.judge_memory.kill_unit(&self.unit);
                parse_stage_outcome(
                    "judge",
                    status,
                    &self.scratch.join(STDOUT_FILE_NAME),
                    &self.scratch.join(STDERR_FILE_NAME),
                    &self.objective,
                )?
            }
            None if self.deadline.is_none_or(|limit| Instant::now() < limit) => return Ok(None),
            None => {
                runtime.judge_memory.kill_unit(&self.unit);
                group_kill(self.child.id())?;
                self.child
                    .wait()
                    .map_err(|error| format!("cannot wait for the judge: {error}"))?;
                Outcome::Judged(invalid(
                    FailureReason::JudgeTimeout,
                    format!(
                        "the judge ran past its time limit of {} s (time_limit_seconds in judge.json)",
                        self.time_limit_seconds
                    ),
                ))
            }
        };
        match outcome {
            Outcome::Judged(judgment) if self.keep_recheck_scratch && judgment.allows_recheck() => {
                for entry in [
                    WORK_DIRECTORY_NAME,
                    TMP_DIRECTORY_NAME,
                    HOME_DIRECTORY_NAME,
                    STDOUT_FILE_NAME,
                    STDERR_FILE_NAME,
                    JUDGE_SCRIPT_NAME,
                ] {
                    remove_dir_all_safe(&self.scratch.join(entry))?;
                }
                Ok(Some(JudgingOutcome::Judged {
                    judgment,
                    recheck_scratch: Some(RecheckScratch {
                        scratch: self.scratch.clone(),
                    }),
                }))
            }
            Outcome::Judged(judgment) => {
                remove_dir_all_safe(&self.scratch)?;
                Ok(Some(JudgingOutcome::Judged {
                    judgment,
                    recheck_scratch: None,
                }))
            }
            Outcome::UsageLimit(line) => {
                remove_dir_all_safe(&self.scratch)?;
                Ok(Some(JudgingOutcome::UsageLimit(line)))
            }
        }
    }

    pub fn wait_outcome_interruptible(
        mut self,
        runtime: &JudgeRuntime<'_>,
        interrupted: &AtomicBool,
    ) -> Result<JudgingOutcome, String> {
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

    pub fn wait(self, runtime: &JudgeRuntime<'_>) -> Result<Outcome, String> {
        assert!(
            !self.keep_recheck_scratch,
            "synchronous wait is only used when recheck scratch is not kept"
        );
        match self.wait_outcome_interruptible(runtime, &AtomicBool::new(false))? {
            JudgingOutcome::Judged {
                judgment,
                recheck_scratch,
            } => {
                assert!(
                    recheck_scratch.is_none(),
                    "synchronous wait never keeps recheck scratch"
                );
                Ok(Outcome::Judged(judgment))
            }
            JudgingOutcome::UsageLimit(line) => Ok(Outcome::UsageLimit(line)),
        }
    }
}

impl Rechecking {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        run: &Path,
        package: &Package,
        number: u64,
        files_directory: &Path,
        files: &[String],
        recheck_scratch: RecheckScratch,
        preliminary: &Judgment,
        delta: &CommitDelta,
        runtime: &JudgeRuntime<'_>,
    ) -> Result<Self, String> {
        let scratch = recheck_scratch.scratch;
        assert!(
            scratch.is_dir(),
            "preserved recheck scratch directory exists for submission {number}"
        );
        match Self::start_in_scratch(
            run,
            package,
            number,
            files_directory,
            files,
            &scratch,
            preliminary,
            delta,
            runtime,
        ) {
            Ok(rechecking) => Ok(rechecking),
            Err(error) => {
                let _ = remove_dir_all_safe(&scratch);
                Err(error)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_in_scratch(
        run: &Path,
        package: &Package,
        number: u64,
        files_directory: &Path,
        files: &[String],
        scratch: &Path,
        preliminary: &Judgment,
        delta: &CommitDelta,
        runtime: &JudgeRuntime<'_>,
    ) -> Result<Self, String> {
        let Some(recheck) = &package.judge.recheck else {
            unreachable!("recheck stage is configured when starting recheck");
        };
        let Some(memory) = runtime.recheck_memory else {
            unreachable!("recheck memory limit was probed for recheck stage");
        };
        let work = scratch.join(RECHECK_WORK_DIRECTORY_NAME);
        let tmp = scratch.join(RECHECK_TMP_DIRECTORY_NAME);
        let home = scratch.join(RECHECK_HOME_DIRECTORY_NAME);
        directory_create(&work)?;
        files_copy(files_directory, files, &work)?;
        let judgment_path = scratch.join(RECHECK_JUDGMENT_FILE_NAME);
        let delta_path = scratch.join(RECHECK_DELTA_FILE_NAME);
        write_readonly_json(&judgment_path, &preliminary.to_recheck_json())?;
        write_readonly_json(&delta_path, delta)?;
        let stdout_path = scratch.join(RECHECK_STDOUT_FILE_NAME);
        let stderr_path = scratch.join(RECHECK_STDERR_FILE_NAME);
        let unit = next_unit_name();
        let results_path = run.join(RESULTS_DIRECTORY_NAME);
        let results_dir = match package.judge.sandbox {
            SandboxMode::None => Some(results_path.as_path()),
            SandboxMode::Bwrap => package
                .judge
                .mount_results
                .then_some(results_path.as_path()),
        };
        let proxy_sockets = match package.judge.sandbox {
            SandboxMode::None => {
                assert!(
                    runtime.judge_proxy_sockets.is_none(),
                    "judge_proxy requires judge sandbox bwrap"
                );
                None
            }
            SandboxMode::Bwrap => runtime.judge_proxy_sockets,
        };
        let child = spawn_stage(SpawnSpec {
            command: &recheck.command,
            script_name: RECHECK_SCRIPT_NAME,
            unit: &unit,
            sandbox: package.judge.sandbox,
            memory,
            bwrap: runtime.bwrap,
            package_directory: &package.directory,
            scratch,
            work: &work,
            work_access: Access::ReadWrite,
            tmp: &tmp,
            home: &home,
            run_env: Some(run),
            results_dir,
            proxy_sockets,
            number,
            is_preflight: false,
            recheck_inputs: Some((judgment_path.as_path(), delta_path.as_path())),
            stdout_path: &stdout_path,
            stderr_path: &stderr_path,
        })?;
        Ok(Self {
            objective: package.judge.objective.clone(),
            scratch: scratch.to_path_buf(),
            child,
            unit,
            time_limit_seconds: recheck.time_limit_seconds,
            deadline: Instant::now().checked_add(Duration::from_secs(recheck.time_limit_seconds)),
        })
    }

    pub fn kill(&mut self, runtime: &JudgeRuntime<'_>) -> Result<(), String> {
        let Some(memory) = runtime.recheck_memory else {
            unreachable!("recheck memory limit was probed for recheck stage");
        };
        memory.kill_unit(&self.unit);
        group_kill(self.child.id())?;
        self.child
            .wait()
            .map_err(|error| format!("cannot wait for the recheck stage: {error}"))?;
        remove_dir_all_safe(&self.scratch)
    }

    pub fn poll(&mut self, runtime: &JudgeRuntime<'_>) -> Result<Option<Outcome>, String> {
        let Some(memory) = runtime.recheck_memory else {
            unreachable!("recheck memory limit was probed for recheck stage");
        };
        let waited = self
            .child
            .try_wait()
            .map_err(|error| format!("cannot wait for the recheck stage: {error}"))?;
        let outcome = match waited {
            Some(status) => {
                memory.kill_unit(&self.unit);
                parse_stage_outcome(
                    "recheck stage",
                    status,
                    &self.scratch.join(RECHECK_STDOUT_FILE_NAME),
                    &self.scratch.join(RECHECK_STDERR_FILE_NAME),
                    &self.objective,
                )?
            }
            None if self.deadline.is_none_or(|limit| Instant::now() < limit) => return Ok(None),
            None => {
                memory.kill_unit(&self.unit);
                group_kill(self.child.id())?;
                self.child
                    .wait()
                    .map_err(|error| format!("cannot wait for the recheck stage: {error}"))?;
                Outcome::Judged(invalid(
                    FailureReason::JudgeTimeout,
                    format!(
                        "the recheck stage ran past its time limit of {} s (recheck.time_limit_seconds in judge.json)",
                        self.time_limit_seconds
                    ),
                ))
            }
        };
        remove_dir_all_safe(&self.scratch)?;
        Ok(Some(outcome))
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

impl Preflighting {
    pub fn start(
        run: &Path,
        package: &Package,
        number: u64,
        files_directory: &Path,
        files: &[String],
        runtime: &JudgeRuntime<'_>,
    ) -> Result<Self, String> {
        let scratch = run
            .join(JUDGE_DIRECTORY_NAME)
            .join(format!("{PREFLIGHT_DIRECTORY_PREFIX}{number}"));
        assert!(!scratch.exists(), "submission {number} is preflighted once");
        directory_create(&scratch)?;
        match Self::start_in_scratch(
            run,
            package,
            number,
            files_directory,
            files,
            &scratch,
            runtime,
        ) {
            Ok(preflighting) => Ok(preflighting),
            Err(error) => {
                let _ = remove_dir_all_safe(&scratch);
                Err(error)
            }
        }
    }

    fn start_in_scratch(
        run: &Path,
        package: &Package,
        number: u64,
        files_directory: &Path,
        files: &[String],
        scratch: &Path,
        runtime: &JudgeRuntime<'_>,
    ) -> Result<Self, String> {
        let Some(preflight) = &package.judge.preflight else {
            unreachable!("preflight stage is configured when starting preflight");
        };
        let Some(memory) = runtime.preflight_memory else {
            unreachable!("preflight memory limit was probed for preflight stage");
        };
        let work = scratch.join(WORK_DIRECTORY_NAME);
        let tmp = scratch.join(TMP_DIRECTORY_NAME);
        let home = scratch.join(HOME_DIRECTORY_NAME);
        directory_create(&work)?;
        files_copy(files_directory, files, &work)?;
        let stdout_path = scratch.join(PREFLIGHT_STDOUT_FILE_NAME);
        let stderr_path = scratch.join(PREFLIGHT_STDERR_FILE_NAME);
        let unit = next_unit_name();
        let results_path = run.join(RESULTS_DIRECTORY_NAME);
        let results_dir = package
            .judge
            .mount_results
            .then_some(results_path.as_path());
        assert!(
            package.judge.sandbox == SandboxMode::Bwrap || runtime.judge_proxy_sockets.is_none(),
            "judge_proxy requires judge sandbox bwrap"
        );
        let Some(deadline) =
            Instant::now().checked_add(Duration::from_secs(preflight.time_limit_seconds))
        else {
            return Err(format!(
                "preflight.time_limit_seconds is {}, which is too large to time; give fewer",
                preflight.time_limit_seconds
            ));
        };
        let child = spawn_stage(SpawnSpec {
            command: &preflight.command,
            script_name: PREFLIGHT_SCRIPT_NAME,
            unit: &unit,
            sandbox: package.judge.sandbox,
            memory,
            bwrap: runtime.bwrap,
            package_directory: &package.directory,
            scratch,
            work: &work,
            work_access: Access::ReadOnly,
            tmp: &tmp,
            home: &home,
            run_env: None,
            results_dir,
            proxy_sockets: None,
            number,
            is_preflight: true,
            recheck_inputs: None,
            stdout_path: &stdout_path,
            stderr_path: &stderr_path,
        })?;
        Ok(Self {
            scratch: scratch.to_path_buf(),
            child,
            unit,
            time_limit_seconds: preflight.time_limit_seconds,
            deadline,
        })
    }

    pub fn kill(&mut self, runtime: &JudgeRuntime<'_>) -> Result<(), String> {
        let Some(memory) = runtime.preflight_memory else {
            unreachable!("preflight memory limit was probed for preflight stage");
        };
        memory.kill_unit(&self.unit);
        group_kill(self.child.id())?;
        self.child
            .wait()
            .map_err(|error| format!("cannot wait for the preflight stage: {error}"))?;
        remove_dir_all_safe(&self.scratch)
    }

    pub fn poll(&mut self, runtime: &JudgeRuntime<'_>) -> Result<Option<PreflightOutcome>, String> {
        let Some(memory) = runtime.preflight_memory else {
            unreachable!("preflight memory limit was probed for preflight stage");
        };
        let waited = self
            .child
            .try_wait()
            .map_err(|error| format!("cannot wait for the preflight stage: {error}"))?;
        let outcome = match waited {
            Some(status) if status.success() => {
                memory.kill_unit(&self.unit);
                PreflightOutcome::Passed
            }
            Some(status) => {
                memory.kill_unit(&self.unit);
                let notes = preflight_notes(
                    status,
                    &self.scratch.join(PREFLIGHT_STDOUT_FILE_NAME),
                    &self.scratch.join(PREFLIGHT_STDERR_FILE_NAME),
                )?;
                PreflightOutcome::Rejected(invalid(FailureReason::Preflight, notes))
            }
            None if Instant::now() < self.deadline => return Ok(None),
            None => {
                memory.kill_unit(&self.unit);
                group_kill(self.child.id())?;
                self.child
                    .wait()
                    .map_err(|error| format!("cannot wait for the preflight stage: {error}"))?;
                PreflightOutcome::Rejected(invalid(
                    FailureReason::JudgeTimeout,
                    format!(
                        "the preflight stage ran past its time limit of {} s (preflight.time_limit_seconds in judge.json)",
                        self.time_limit_seconds
                    ),
                ))
            }
        };
        remove_dir_all_safe(&self.scratch)?;
        Ok(Some(outcome))
    }

    pub fn wait_interruptible(
        mut self,
        runtime: &JudgeRuntime<'_>,
        interrupted: &AtomicBool,
    ) -> Result<PreflightOutcome, String> {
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

    pub fn wait(self, runtime: &JudgeRuntime<'_>) -> Result<PreflightOutcome, String> {
        self.wait_interruptible(runtime, &AtomicBool::new(false))
    }
}
