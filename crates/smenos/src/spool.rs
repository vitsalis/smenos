use crate::config::{
    AGENT_VARIABLE, Objective, RECORD_FILE_NAME, RESULTS_COMMAND, RETRACT_COMMAND, RUN_VARIABLE,
    SUBMIT_COMMAND, SUBMIT_DIRECTORY_NAME, SUBMIT_WORK_DIRECTORY_NAME, directory_create,
};
use crate::fs_safe::{
    CleanupMode, chmod_dir_nofollow, ensure_owner_rwx_io, has_control_char, live_cleanup_mode,
    open_dir_nofollow, open_regular_nofollow, open_staged_regular_at, proc_fd_child_path,
    read_dir_at, read_staged_regular_at, remove_dir_all_safe, remove_untrusted_dir,
    validate_filename,
};
use crate::judge::POLL_PAUSE;
use crate::results::{self, Judged, Score, Verdict, author_directory, files_directory};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const TEMPORARY_SUFFIX: &str = ".tmp";
const NUMBER_SUFFIX: &str = ".number";
const NUMBER_TEMP_INFIX: &str = ".number.";
const REPLY_SUFFIX: &str = ".reply";
const REPLY_TEMP_INFIX: &str = ".reply.";
const RETRACT_SUFFIX: &str = ".retract";
const REPLACE_SUFFIX: &str = ".replace";
const RESULTS_SUFFIX: &str = ".results";
const REQUEST_FILE_NAME: &str = "request.json";
const ATTACHMENT_PREFIX: &str = "att.";
const SPOOL_NAME_BYTES_MAX: usize = 200;
const HEADER_SINGLE: &str = "number\tverdict\tmeasure\trecord\tnotes";
const HEADER_FRONTIER: &str = "number\tverdict\tmetrics\tfrontier\tnotes";
const HEADER_CATALOG: &str = "number\tverdict\tdedup_key\ttags\tnotes";

static REPLY_COUNTER: AtomicU64 = AtomicU64::new(0);
static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SpooledKind {
    RawSubmit,
    ReplaceSubmit,
    Retract,
    Results,
}

pub struct Spooled {
    pub agent: u32,
    pub kind: SpooledKind,
    name: String,
    pub directory: PathBuf,
    modified: SystemTime,
}

pub struct StagedSpool {
    pub agent: u32,
    pub kind: SpooledKind,
    spooled_directory: PathBuf,
    staged_directory: PathBuf,
}

pub struct Accepted {
    pub number: u64,
    pub agent: u32,
    pub leg: u64,
    pub leg_number: u64,
    pub files: Result<Vec<String>, String>,
}

pub enum StageError {
    Rejected(String),
    Fatal(String),
}

pub struct StagedPublishDir {
    temp: Option<PathBuf>,
    names: Vec<String>,
}

impl Drop for StagedPublishDir {
    fn drop(&mut self) {
        if let Some(temp) = self.temp.take() {
            let _ = remove_dir_all_safe(&temp);
        }
    }
}

impl StagedPublishDir {
    pub(crate) fn create(work_dir: &Path, agent: u32) -> Result<Self, String> {
        ensure_owner_rwx_io(work_dir)
            .map_err(|error| format!("cannot prepare {}: {error}", work_dir.display()))?;
        let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = work_dir.join(format!("publish-{agent}-{seq}{TEMPORARY_SUFFIX}"));
        remove_dir_all_safe(&temp)?;
        std::fs::create_dir(&temp)
            .map_err(|error| format!("cannot create {}: {error}", temp.display()))?;
        Ok(Self {
            temp: Some(temp),
            names: Vec::new(),
        })
    }

    pub(crate) fn stream_file(&mut self, name: String, mut source: File) -> Result<(), StageError> {
        assert!(
            validate_filename(&name).is_ok(),
            "staged submission filename {name:?} was validated"
        );
        let Some(temp) = &self.temp else {
            unreachable!("staged publish dir has not been published yet");
        };
        let target = temp.join(&name);
        let mut dst = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|error| {
                StageError::Fatal(format!(
                    "cannot create submission file {name:?} at {}: {error}",
                    target.display()
                ))
            })?;
        let mut buf = [0_u8; 8192];
        loop {
            let read = match source.read(&mut buf) {
                Ok(0) => break,
                Ok(count) => count,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(StageError::Rejected(format!(
                        "cannot read submission file {name:?}: {error}"
                    )));
                }
            };
            dst.write_all(&buf[..read]).map_err(|error| {
                StageError::Fatal(format!(
                    "cannot write submission file {name:?} to {}: {error}",
                    target.display()
                ))
            })?;
        }
        drop(dst);
        drop(source);
        self.names.push(name);
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub fn publish(mut self, run: &Path, agent: u32, number: u64) -> Result<Vec<String>, String> {
        assert!(
            !results::path(run, Some(agent), number).exists(),
            "result {number} does not already exist"
        );
        assert!(
            !self.names.is_empty(),
            "verified submission {number} has at least one file"
        );
        let Some(temp) = self.temp.as_ref() else {
            unreachable!("staged publish dir has not been published yet");
        };
        directory_create(&author_directory(run, Some(agent)))?;
        let dest = files_directory(run, Some(agent), number);
        remove_dir_all_safe(&dest)?;
        std::fs::rename(temp, &dest).map_err(|error| {
            format!(
                "cannot stage submission files to {}: {error}",
                dest.display()
            )
        })?;
        self.temp = None;
        self.names.sort();
        Ok(std::mem::take(&mut self.names))
    }
}

pub struct StagedReplace {
    pub staged: StagedPublishDir,
    pub replaces: Vec<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetractRequest {
    submission: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceSubmitRequest {
    files: Vec<String>,
    replaces: Vec<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultsRequest {}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum SpoolReply {
    Submitted {
        number: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        notes: Vec<String>,
    },
    Retracted {
        message: String,
    },
    Results {
        output: String,
    },
    Error {
        error: String,
    },
}

pub fn directory(run: &Path, agent: u32) -> PathBuf {
    run.join(SUBMIT_DIRECTORY_NAME).join(agent.to_string())
}

pub fn work_directory(run: &Path) -> PathBuf {
    run.join(SUBMIT_WORK_DIRECTORY_NAME)
}

pub fn clear_work_directory(run: &Path) -> Result<(), String> {
    let work_dir = work_directory(run);
    let meta = match std::fs::symlink_metadata(&work_dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot inspect {}: {error}", work_dir.display())),
    };
    if !meta.file_type().is_dir() {
        return Err(format!("{} is not a directory", work_dir.display()));
    }
    ensure_owner_rwx_io(&work_dir)
        .map_err(|error| format!("cannot prepare {}: {error}", work_dir.display()))?;
    let entries = std::fs::read_dir(&work_dir)
        .map_err(|error| format!("cannot read {}: {error}", work_dir.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("cannot read {}: {error}", work_dir.display()))?;
        remove_untrusted_dir(&work_dir, &entry.path(), CleanupMode::Stopped)?;
    }
    Ok(())
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn copy_client_file(source: &Path, target: &Path) -> Result<(), String> {
    let mut src = open_regular_nofollow(source)?;
    let mut dst = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|error| format!("cannot create {}: {error}", target.display()))?;
    std::io::copy(&mut src, &mut dst)
        .map(|_| ())
        .map_err(|error| format!("cannot copy {}: {error}", source.display()))
}

fn split_flag(arg: &str) -> Option<(&str, Option<&str>)> {
    if !arg.starts_with("--") || arg == "--" {
        return None;
    }
    match arg.split_once('=') {
        Some((flag, value)) => Some((flag, Some(value))),
        None => Some((arg, None)),
    }
}

fn take_value<'a>(
    flag: &str,
    inline: Option<&'a str>,
    args: &'a [String],
    index: &mut usize,
) -> Result<&'a str, String> {
    if let Some(value) = inline {
        return Ok(value);
    }
    let Some(next) = args.get(*index) else {
        return Err(format!("{flag} requires a value"));
    };
    *index += 1;
    Ok(next.as_str())
}

fn parse_submission_number(raw: &str) -> Result<u64, String> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "invalid submission number {raw:?}; give a positive submission number such as 1"
        ));
    }
    let number: u64 = raw.parse().map_err(|_| {
        format!("invalid submission number {raw:?}; give a positive submission number such as 1")
    })?;
    if number == 0 {
        return Err(format!(
            "invalid submission number {raw:?}; submission numbers start at 1"
        ));
    }
    Ok(number)
}

fn caller() -> Result<(PathBuf, u32), String> {
    let outside = || {
        format!(
            "{RUN_VARIABLE} and {AGENT_VARIABLE} are not both set: `{SUBMIT_COMMAND}`, `{RETRACT_COMMAND}` and `{RESULTS_COMMAND}` are run by an agent of a swarm; use `smenos status <run>` to see a run from outside"
        )
    };
    let run = std::env::var(RUN_VARIABLE).map_err(|_| outside())?;
    let agent = std::env::var(AGENT_VARIABLE).map_err(|_| outside())?;
    let agent: u32 = agent
        .parse()
        .map_err(|_| format!("{AGENT_VARIABLE} is {agent:?}, which is not an agent's number"))?;
    if agent == 0 {
        return Err(format!("{AGENT_VARIABLE} is 0; agent numbers start at 1"));
    }
    let run_path = PathBuf::from(run);
    let spool_dir = directory(&run_path, agent);
    let metadata = std::fs::symlink_metadata(&spool_dir).map_err(|error| {
        format!(
            "spool directory {} is unavailable ({error}); `{SUBMIT_COMMAND}`, `{RETRACT_COMMAND}` and `{RESULTS_COMMAND}` must run inside an active agent session",
            spool_dir.display()
        )
    })?;
    if !metadata.file_type().is_dir() {
        return Err(format!("{} is not a directory", spool_dir.display()));
    }
    Ok((run_path, agent))
}

fn wait_for_reply(complete: &Path) -> Result<SpoolReply, String> {
    let reply_path = suffixed(complete, REPLY_SUFFIX);
    let reply: SpoolReply = loop {
        match std::fs::read(&reply_path) {
            Ok(bytes) => {
                let parsed: SpoolReply = serde_json::from_slice(&bytes)
                    .map_err(|error| format!("cannot parse {}: {error}", reply_path.display()))?;
                break parsed;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                std::thread::sleep(POLL_PAUSE);
            }
            Err(error) => {
                return Err(format!("cannot read {}: {error}", reply_path.display()));
            }
        }
    };
    std::fs::remove_file(&reply_path)
        .map_err(|error| format!("cannot remove {}: {error}", reply_path.display()))?;
    Ok(reply)
}

pub fn submit(arguments: &[String]) -> Result<(), String> {
    let (run, agent) = caller()?;
    let mut replaces: Vec<u64> = Vec::new();
    let mut seen_replaces: HashSet<u64> = HashSet::new();
    let mut files: Vec<String> = Vec::new();
    let mut positional_only = false;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        if !positional_only && arg == "--" {
            positional_only = true;
            continue;
        }
        if !positional_only && let Some((flag, inline)) = split_flag(arg) {
            match flag {
                "--replaces" => {
                    let value = take_value(flag, inline, arguments, &mut index)?;
                    if value.is_empty() {
                        return Err(
                            "--replaces requires one or more submission numbers such as 1,2"
                                .to_owned(),
                        );
                    }
                    for part in value.split(',') {
                        let id = parse_submission_number(part)?;
                        if !seen_replaces.insert(id) {
                            return Err(format!("--replaces names submission {id} more than once"));
                        }
                        replaces.push(id);
                    }
                }
                _ => {
                    return Err(format!(
                        "unknown flag {flag:?}; use `{SUBMIT_COMMAND} [--replaces <n>]... <file>...`"
                    ));
                }
            }
        } else {
            files.push(arg.clone());
        }
    }
    if files.is_empty() {
        return Err(if replaces.is_empty() {
            format!("no file was named; use `{SUBMIT_COMMAND} <file>...`")
        } else {
            format!("no file was named; use `{SUBMIT_COMMAND} [--replaces <n>]... <file>...`")
        });
    }
    let mut names = HashSet::new();
    let mut ordered_names = Vec::with_capacity(files.len());
    for file in &files {
        let path = Path::new(file);
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|error| format!("cannot read {file}: {error}; name files that exist"))?;
        if !metadata.file_type().is_file() {
            return Err(format!(
                "{file} is not a regular file; name each file to submit"
            ));
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return Err(format!("{file} has no UTF-8 file name; rename it"));
        };
        validate_filename(name)?;
        if !names.insert(name) {
            return Err(format!(
                "two files are named {name}; the judge gets the files by name in one directory, so rename one"
            ));
        }
        ordered_names.push(name.to_owned());
    }
    let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        unreachable!("the clock is after 1970");
    };
    if replaces.is_empty() {
        let complete =
            directory(&run, agent).join(format!("{}-{}", since.as_nanos(), std::process::id()));
        let temporary = suffixed(&complete, TEMPORARY_SUFFIX);
        std::fs::create_dir(&temporary)
            .map_err(|error| format!("cannot create {}: {error}", temporary.display()))?;
        for (file, name) in files.iter().zip(&ordered_names) {
            let target = temporary.join(name);
            if let Err(error) = copy_client_file(Path::new(file), &target) {
                let _ = std::fs::remove_dir_all(&temporary);
                return Err(error);
            }
        }
        std::fs::rename(&temporary, &complete)
            .map_err(|error| format!("cannot complete {}: {error}", complete.display()))?;
        let answer = suffixed(&complete, NUMBER_SUFFIX);
        let number: u64 = loop {
            if let Ok(text) = std::fs::read_to_string(&answer)
                && let Some(Ok(number)) = text.strip_suffix('\n').map(str::parse)
            {
                break number;
            }
            std::thread::sleep(POLL_PAUSE);
        };
        std::fs::remove_file(&answer)
            .map_err(|error| format!("cannot remove {}: {error}", answer.display()))?;
        println!("{number}");
        return Ok(());
    }
    let complete = directory(&run, agent).join(format!(
        "{}-{}{REPLACE_SUFFIX}",
        since.as_nanos(),
        std::process::id()
    ));
    let temporary = suffixed(&complete, TEMPORARY_SUFFIX);
    std::fs::create_dir(&temporary)
        .map_err(|error| format!("cannot create {}: {error}", temporary.display()))?;
    let request = ReplaceSubmitRequest {
        files: ordered_names.clone(),
        replaces,
    };
    let Ok(bytes) = serde_json::to_vec(&request) else {
        unreachable!("replace submit request serializes");
    };
    if let Err(error) = std::fs::write(temporary.join(REQUEST_FILE_NAME), &bytes) {
        let _ = std::fs::remove_dir_all(&temporary);
        return Err(format!("cannot write submit request: {error}"));
    }
    for (file, name) in files.iter().zip(&ordered_names) {
        let target = temporary.join(format!("{ATTACHMENT_PREFIX}{name}"));
        if let Err(error) = copy_client_file(Path::new(file), &target) {
            let _ = std::fs::remove_dir_all(&temporary);
            return Err(error);
        }
    }
    if let Err(error) = std::fs::rename(&temporary, &complete) {
        let _ = std::fs::remove_dir_all(&temporary);
        return Err(format!("cannot complete {}: {error}", complete.display()));
    }
    match wait_for_reply(&complete)? {
        SpoolReply::Submitted { number, notes } => {
            println!("{number}");
            for note in notes {
                eprintln!("smenos: {note}");
            }
            Ok(())
        }
        SpoolReply::Error { error } => Err(error),
        SpoolReply::Retracted { .. } | SpoolReply::Results { .. } => {
            Err("unexpected spool reply for submit".to_owned())
        }
    }
}

pub fn retract(arguments: &[String]) -> Result<(), String> {
    let (run, agent) = caller()?;
    let submission = match arguments {
        [] => {
            return Err(format!(
                "missing submission number; use `{RETRACT_COMMAND} <n>`"
            ));
        }
        [raw] => parse_submission_number(raw)?,
        [_, extra, ..] => {
            return Err(format!(
                "unexpected argument {extra:?}; use `{RETRACT_COMMAND} <n>`"
            ));
        }
    };
    let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        unreachable!("the clock is after 1970");
    };
    let complete = directory(&run, agent).join(format!(
        "{}-{}{RETRACT_SUFFIX}",
        since.as_nanos(),
        std::process::id()
    ));
    let temporary = suffixed(&complete, TEMPORARY_SUFFIX);
    std::fs::create_dir(&temporary)
        .map_err(|error| format!("cannot create {}: {error}", temporary.display()))?;
    let request = RetractRequest { submission };
    let Ok(bytes) = serde_json::to_vec(&request) else {
        unreachable!("retract request serializes");
    };
    if let Err(error) = std::fs::write(temporary.join(REQUEST_FILE_NAME), &bytes) {
        let _ = std::fs::remove_dir_all(&temporary);
        return Err(format!("cannot write retract request: {error}"));
    }
    if let Err(error) = std::fs::rename(&temporary, &complete) {
        let _ = std::fs::remove_dir_all(&temporary);
        return Err(format!("cannot complete {}: {error}", complete.display()));
    }
    match wait_for_reply(&complete)? {
        SpoolReply::Retracted { message } => {
            println!("{message}");
            Ok(())
        }
        SpoolReply::Error { error } => Err(error),
        SpoolReply::Submitted { .. } | SpoolReply::Results { .. } => {
            Err("unexpected spool reply for retract".to_owned())
        }
    }
}

pub fn format_leg_results(
    judged: &[Judged],
    agent: u32,
    current_leg: u64,
    objective: &Objective,
    isolated: bool,
) -> String {
    let header = match objective {
        Objective::SingleDirection { .. } => HEADER_SINGLE,
        Objective::ParetoFrontier { .. } => HEADER_FRONTIER,
        Objective::Catalog => HEADER_CATALOG,
    };
    let mut own_leg: Vec<&Judged> = judged
        .iter()
        .filter(|result| result.agent == Some(agent) && result.leg == Some(current_leg))
        .collect();
    own_leg.sort_by_key(|result| Reverse(result.leg_number));
    let mut output = format!("{header}\n");
    if matches!(objective, Objective::Catalog) {
        for result in own_leg {
            let Some(leg_number) = result.leg_number else {
                unreachable!("agent submission has leg_number");
            };
            let Ok(notes) = serde_json::to_string(result.notes()) else {
                unreachable!("a string serializes");
            };
            let verdict = result.verdict.label();
            let score = match &result.verdict {
                Verdict::Valid { score, .. } | Verdict::Withdrawn { score, .. } => Some(score),
                Verdict::Invalid { .. } | Verdict::Retracted { .. } => None,
            };
            let (dedup_key, tags) = match score {
                Some(Score::Finding { dedup_key, tags }) => (
                    dedup_key.as_str(),
                    if tags.is_empty() {
                        "-".to_owned()
                    } else {
                        results::format_tags(tags)
                    },
                ),
                Some(Score::Measure { .. } | Score::Metrics { .. }) => {
                    unreachable!("catalog result has a finding score");
                }
                None => ("-", "-".to_owned()),
            };
            output.push_str(&format!(
                "{leg_number}\t{verdict}\t{dedup_key}\t{tags}\t{notes}\n"
            ));
        }
        return output;
    }
    let top: HashSet<u64> = if isolated {
        results::frontier(
            judged.iter().filter(|result| {
                result.agent.is_none()
                    || (result.agent == Some(agent) && result.leg == Some(current_leg))
            }),
            objective,
        )
        .into_iter()
        .map(|result| result.number)
        .collect()
    } else {
        results::frontier(judged, objective)
            .into_iter()
            .map(|result| result.number)
            .collect()
    };
    let mark = match objective {
        Objective::SingleDirection { .. } => "record",
        Objective::ParetoFrontier { .. } => "frontier",
        Objective::Catalog => unreachable!("catalog handled above"),
    };
    for result in own_leg {
        let Some(leg_number) = result.leg_number else {
            unreachable!("agent submission has leg_number");
        };
        let Ok(notes) = serde_json::to_string(result.notes()) else {
            unreachable!("a string serializes");
        };
        let verdict = result.verdict.label();
        let score = match &result.verdict {
            Verdict::Valid { score, .. } | Verdict::Withdrawn { score, .. } => Some(score),
            Verdict::Invalid { .. } | Verdict::Retracted { .. } => None,
        };
        let score = match score {
            Some(Score::Measure { measure }) => measure.to_string(),
            Some(Score::Metrics { metrics }) => results::format_metrics(metrics),
            Some(Score::Finding { .. }) => unreachable!("catalog handled above"),
            None => "-".to_owned(),
        };
        let standing = if top.contains(&result.number) {
            mark
        } else {
            "-"
        };
        output.push_str(&format!(
            "{leg_number}\t{verdict}\t{score}\t{standing}\t{notes}\n"
        ));
    }
    output
}

pub fn results(arguments: &[String]) -> Result<(), String> {
    if let Some(extra) = arguments.first() {
        return Err(format!(
            "unexpected argument {extra:?}; use `{RESULTS_COMMAND}`"
        ));
    }
    let (run, agent) = caller()?;
    let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        unreachable!("the clock is after 1970");
    };
    let complete = directory(&run, agent).join(format!(
        "{}-{}{RESULTS_SUFFIX}",
        since.as_nanos(),
        std::process::id()
    ));
    let temporary = suffixed(&complete, TEMPORARY_SUFFIX);
    std::fs::create_dir(&temporary)
        .map_err(|error| format!("cannot create {}: {error}", temporary.display()))?;
    let Ok(bytes) = serde_json::to_vec(&ResultsRequest {}) else {
        unreachable!("results request serializes");
    };
    if let Err(error) = std::fs::write(temporary.join(REQUEST_FILE_NAME), &bytes) {
        let _ = std::fs::remove_dir_all(&temporary);
        return Err(format!("cannot write results request: {error}"));
    }
    if let Err(error) = std::fs::rename(&temporary, &complete) {
        let _ = std::fs::remove_dir_all(&temporary);
        return Err(format!("cannot complete {}: {error}", complete.display()));
    }
    match wait_for_reply(&complete)? {
        SpoolReply::Results { output } => {
            print!("{output}");
            Ok(())
        }
        SpoolReply::Error { error } => Err(error),
        SpoolReply::Submitted { .. } | SpoolReply::Retracted { .. } => {
            Err("unexpected spool reply for results".to_owned())
        }
    }
}

fn spool_entry_ignored(name: &[u8]) -> bool {
    name.len() > SPOOL_NAME_BYTES_MAX
        || name.ends_with(TEMPORARY_SUFFIX.as_bytes())
        || name.ends_with(NUMBER_SUFFIX.as_bytes())
        || name
            .windows(NUMBER_TEMP_INFIX.len())
            .any(|window| window == NUMBER_TEMP_INFIX.as_bytes())
        || name.ends_with(REPLY_SUFFIX.as_bytes())
        || name
            .windows(REPLY_TEMP_INFIX.len())
            .any(|window| window == REPLY_TEMP_INFIX.as_bytes())
}

fn is_submit_staging_dir_name(name: &str) -> bool {
    name.len() <= SPOOL_NAME_BYTES_MAX
        && !has_control_char(name)
        && name.ends_with(TEMPORARY_SUFFIX)
        && !name.ends_with(".retract.tmp")
        && !name.ends_with(".results.tmp")
        && !name.contains(NUMBER_TEMP_INFIX)
        && !name.contains(REPLY_TEMP_INFIX)
        && !name.contains(".unreadable-")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StagingDirState {
    pub dev: u64,
    pub ino: u64,
    pub bytes: u64,
}

pub fn inflight_submit_staging_dirs(
    run: &Path,
    agent: u32,
    scan_deadline: Instant,
) -> BTreeMap<String, StagingDirState> {
    if Instant::now() >= scan_deadline {
        return BTreeMap::new();
    }
    let spool_dir = directory(run, agent);
    let Ok(dir_fd) = open_dir_nofollow(&spool_dir) else {
        return BTreeMap::new();
    };
    let Ok(entries) = read_dir_at(&dir_fd, &spool_dir) else {
        return BTreeMap::new();
    };
    let mut staged = BTreeMap::new();
    for entry in entries {
        if Instant::now() >= scan_deadline {
            return BTreeMap::new();
        }
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !is_submit_staging_dir_name(&name) {
            continue;
        }
        let child_path = proc_fd_child_path(&dir_fd, &name);
        let Ok(sub_fd) = open_dir_nofollow(&child_path) else {
            continue;
        };
        let Ok(sub_meta) = sub_fd.metadata() else {
            continue;
        };
        if !sub_meta.file_type().is_dir() {
            continue;
        }
        let Ok(sub_entries) = read_dir_at(&sub_fd, &child_path) else {
            continue;
        };
        let mut dir_bytes = 0_u64;
        for sub_entry in sub_entries {
            if Instant::now() >= scan_deadline {
                return BTreeMap::new();
            }
            let Ok(sub_entry) = sub_entry else {
                continue;
            };
            let Ok(sub_name) = sub_entry.file_name().into_string() else {
                continue;
            };
            if validate_filename(&sub_name).is_err() {
                continue;
            }
            let file_path = proc_fd_child_path(&sub_fd, &sub_name);
            if let Ok(file_meta) = std::fs::symlink_metadata(&file_path)
                && file_meta.file_type().is_file()
            {
                dir_bytes = dir_bytes.saturating_add(file_meta.len());
            }
        }
        staged.insert(
            name,
            StagingDirState {
                dev: sub_meta.dev(),
                ino: sub_meta.ino(),
                bytes: dir_bytes,
            },
        );
    }
    staged
}

pub fn scan(run: &Path, agents: u32) -> Result<Vec<Spooled>, String> {
    let mut spooled = Vec::new();
    'agents: for agent in 1..=agents {
        let directory = directory(run, agent);
        let unreadable = |error| format!("cannot read {}: {error}", directory.display());
        match ensure_owner_rwx_io(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::PermissionDenied => continue 'agents,
            Err(error) => return Err(unreadable(error)),
        }
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::PermissionDenied => continue 'agents,
            Err(error) => return Err(unreadable(error)),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == ErrorKind::PermissionDenied => continue 'agents,
                Err(error) => return Err(unreadable(error)),
            };
            let raw_name = entry.file_name();
            if spool_entry_ignored(raw_name.as_encoded_bytes()) {
                continue;
            }
            let Ok(name) = raw_name.into_string() else {
                continue;
            };
            if has_control_char(&name) {
                continue;
            }
            let path = entry.path();
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) if error.kind() == ErrorKind::PermissionDenied => continue 'agents,
                Err(error) => return Err(unreadable(error)),
            };
            if !metadata.file_type().is_dir() {
                continue;
            }
            let modified = match metadata.modified() {
                Ok(modified) => modified,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(unreadable(error)),
            };
            let kind = if name.ends_with(RETRACT_SUFFIX) {
                SpooledKind::Retract
            } else if name.ends_with(REPLACE_SUFFIX) {
                SpooledKind::ReplaceSubmit
            } else if name.ends_with(RESULTS_SUFFIX) {
                SpooledKind::Results
            } else {
                SpooledKind::RawSubmit
            };
            spooled.push(Spooled {
                agent,
                kind,
                name,
                directory: path,
                modified,
            });
        }
    }
    spooled.sort_by(|a, b| {
        (a.modified, a.agent, &a.directory).cmp(&(b.modified, b.agent, &b.directory))
    });
    Ok(spooled)
}

fn write_number(spooled_dir: &Path, number: u64) -> Result<(), String> {
    if let Some(parent) = spooled_dir.parent() {
        let _ = ensure_owner_rwx_io(parent);
    }
    let payload = format!("{number}\n");
    let target = suffixed(spooled_dir, NUMBER_SUFFIX);
    let pid = std::process::id();
    let mut retried_chmod = false;
    let (temp, mut file) = loop {
        let seq = REPLY_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = suffixed(
            spooled_dir,
            &format!("{NUMBER_TEMP_INFIX}{pid}-{seq}{TEMPORARY_SUFFIX}"),
        );
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) if error.kind() == ErrorKind::PermissionDenied && !retried_chmod => {
                retried_chmod = true;
                if let Some(parent) = spooled_dir.parent() {
                    let _ = ensure_owner_rwx_io(parent);
                }
            }
            Err(error) if error.kind() == ErrorKind::PermissionDenied => return Ok(()),
            Err(error) => {
                return Err(format!("cannot create {}: {error}", candidate.display()));
            }
        }
    };
    if let Err(error) = file.write_all(payload.as_bytes()) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("cannot write {}: {error}", temp.display()));
    }
    drop(file);
    let rename_result = match std::fs::rename(&temp, &target) {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            if let Some(parent) = spooled_dir.parent() {
                let _ = ensure_owner_rwx_io(parent);
            }
            std::fs::rename(&temp, &target)
        }
        other => other,
    };
    match rename_result {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::IsADirectory
                    | ErrorKind::NotADirectory
                    | ErrorKind::DirectoryNotEmpty
                    | ErrorKind::NotFound
                    | ErrorKind::PermissionDenied
            ) =>
        {
            let _ = std::fs::remove_file(&temp);
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(format!(
                "cannot rename {} to {}: {error}",
                temp.display(),
                target.display()
            ))
        }
    }
}

fn stage_raw_submission(
    work_dir: &Path,
    directory: &Path,
    agent: u32,
    forbid_record_json: bool,
) -> Result<StagedPublishDir, StageError> {
    let dir = open_dir_nofollow(directory).map_err(StageError::Rejected)?;
    let entries = read_dir_at(&dir, directory).map_err(StageError::Rejected)?;
    let mut staged_publish =
        StagedPublishDir::create(work_dir, agent).map_err(StageError::Fatal)?;
    let mut seen = HashSet::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            StageError::Rejected(format!("cannot read {}: {error}", directory.display()))
        })?;
        let Ok(name) = entry.file_name().into_string() else {
            return Err(StageError::Rejected(format!(
                "{} holds a file whose name is not UTF-8",
                directory.display()
            )));
        };
        validate_filename(&name).map_err(StageError::Rejected)?;
        if forbid_record_json && name == RECORD_FILE_NAME {
            return Err(StageError::Rejected(format!(
                "file name {RECORD_FILE_NAME:?} is reserved for record metadata on single-direction packages; rename that file"
            )));
        }
        if !seen.insert(name.clone()) {
            return Err(StageError::Rejected(format!(
                "{name} in {} appeared more than once",
                directory.display()
            )));
        }
        let file = open_staged_regular_at(&dir, directory, &name).map_err(StageError::Rejected)?;
        staged_publish.stream_file(name, file)?;
    }
    if staged_publish.is_empty() {
        return Err(StageError::Rejected(format!(
            "{} holds no files",
            directory.display()
        )));
    }
    Ok(staged_publish)
}

pub fn accept(
    run: &Path,
    staged: &StagedSpool,
    number: u64,
    leg: u64,
    leg_number: u64,
    forbid_record_json: bool,
) -> Result<Accepted, String> {
    assert!(
        staged.kind == SpooledKind::RawSubmit,
        "accept only handles raw submission directories"
    );
    let work_dir = work_directory(run);
    let files = match stage_raw_submission(
        &work_dir,
        &staged.staged_directory,
        staged.agent,
        forbid_record_json,
    ) {
        Ok(staged_publish) => match staged_publish.publish(run, staged.agent, number) {
            Ok(names) => Ok(names),
            Err(error) => {
                let _ =
                    remove_untrusted_dir(&work_dir, &staged.staged_directory, live_cleanup_mode());
                return Err(error);
            }
        },
        Err(StageError::Rejected(reason)) => Err(reason),
        Err(StageError::Fatal(error)) => {
            let _ = remove_untrusted_dir(&work_dir, &staged.staged_directory, live_cleanup_mode());
            return Err(error);
        }
    };
    let write_result = write_number(&staged.spooled_directory, leg_number);
    let _ = remove_untrusted_dir(&work_dir, &staged.staged_directory, live_cleanup_mode());
    write_result?;
    Ok(Accepted {
        number,
        agent: staged.agent,
        leg,
        leg_number,
        files,
    })
}

fn check_only_request(dir: &File, display_dir: &Path) -> Result<(), String> {
    let mut saw_request = false;
    for entry in read_dir_at(dir, display_dir)? {
        let entry =
            entry.map_err(|error| format!("cannot read {}: {error}", display_dir.display()))?;
        let Ok(entry_name) = entry.file_name().into_string() else {
            return Err("spool request directory holds a non-UTF-8 file name".to_owned());
        };
        if entry_name == REQUEST_FILE_NAME {
            let _ = open_staged_regular_at(dir, display_dir, &entry_name)?;
            saw_request = true;
        } else if entry_name.starts_with(ATTACHMENT_PREFIX) {
            return Err("unexpected attachment in spool request".to_owned());
        } else {
            return Err(format!("unexpected entry {entry_name:?} in spool request"));
        }
    }
    if !saw_request {
        return Err(format!("missing {REQUEST_FILE_NAME} in spool request"));
    }
    Ok(())
}

fn check_attachments_and_stage(
    work_dir: &Path,
    dir: &File,
    display_dir: &Path,
    agent: u32,
    expected: &[String],
    forbid_record_json: bool,
    kind_label: &str,
) -> Result<StagedPublishDir, StageError> {
    assert!(
        !expected.is_empty(),
        "check_attachments_and_stage requires at least one expected file"
    );
    let mut expected_sorted = Vec::with_capacity(expected.len());
    let mut expected_set = HashSet::new();
    for name in expected {
        validate_filename(name).map_err(StageError::Rejected)?;
        if forbid_record_json && name == RECORD_FILE_NAME {
            return Err(StageError::Rejected(format!(
                "file name {RECORD_FILE_NAME:?} is reserved for record metadata on single-direction packages; rename that file"
            )));
        }
        if !expected_set.insert(name.as_str()) {
            return Err(StageError::Rejected(format!(
                "file name {name:?} is listed more than once"
            )));
        }
        expected_sorted.push(name.clone());
    }
    expected_sorted.sort();
    let entries = read_dir_at(dir, display_dir).map_err(StageError::Rejected)?;
    let mut staged_publish =
        StagedPublishDir::create(work_dir, agent).map_err(StageError::Fatal)?;
    let mut seen_names = HashSet::with_capacity(expected_sorted.len());
    let mut saw_request = false;
    for entry in entries {
        let entry = entry.map_err(|error| {
            StageError::Rejected(format!("cannot read {}: {error}", display_dir.display()))
        })?;
        let Ok(entry_name) = entry.file_name().into_string() else {
            return Err(StageError::Rejected(format!(
                "{kind_label} request directory holds a non-UTF-8 file name"
            )));
        };
        if entry_name == REQUEST_FILE_NAME {
            let _ = open_staged_regular_at(dir, display_dir, &entry_name)
                .map_err(StageError::Rejected)?;
            saw_request = true;
        } else if let Some(att_name) = entry_name.strip_prefix(ATTACHMENT_PREFIX) {
            if !expected_set.contains(att_name) {
                return Err(StageError::Rejected(format!(
                    "attachment files must match {:?}",
                    expected_sorted
                )));
            }
            if !seen_names.insert(att_name.to_owned()) {
                return Err(StageError::Rejected(format!(
                    "{entry_name} in {} appeared more than once",
                    display_dir.display()
                )));
            }
            let file = open_staged_regular_at(dir, display_dir, &entry_name)
                .map_err(StageError::Rejected)?;
            staged_publish.stream_file(att_name.to_owned(), file)?;
        } else {
            return Err(StageError::Rejected(format!(
                "unexpected entry {entry_name:?} in {kind_label} request"
            )));
        }
    }
    if !saw_request {
        return Err(StageError::Rejected(format!(
            "missing {REQUEST_FILE_NAME} in {kind_label} request"
        )));
    }
    if staged_publish.len() != expected_sorted.len() {
        return Err(StageError::Rejected(format!(
            "attachment files must match {:?}",
            expected_sorted
        )));
    }
    Ok(staged_publish)
}

pub fn stage_spooled(run: &Path, spooled: &Spooled) -> Result<Option<StagedSpool>, String> {
    let work_dir = work_directory(run);
    ensure_owner_rwx_io(&work_dir)
        .map_err(|error| format!("cannot prepare {}: {error}", work_dir.display()))?;
    let seq = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staged = work_dir.join(format!("{}-{seq}-{}", spooled.agent, spooled.name));
    let rename_result = match std::fs::rename(&spooled.directory, &staged) {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            let _ = ensure_owner_rwx_io(&directory(run, spooled.agent));
            let _ = chmod_dir_nofollow(&spooled.directory);
            std::fs::rename(&spooled.directory, &staged)
        }
        other => other,
    };
    match rename_result {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            if spooled.kind != SpooledKind::RawSubmit {
                let _ = write_reply(
                    &spooled.directory,
                    &SpoolReply::Error {
                        error: format!("cannot stage spool request: permission denied ({error})"),
                    },
                );
            }
            let ignored = suffixed(
                &spooled.directory,
                &format!(".unreadable-{seq}{TEMPORARY_SUFFIX}"),
            );
            let _ = std::fs::rename(&spooled.directory, &ignored);
            return Ok(None);
        }
        Err(error) => {
            return Err(format!(
                "cannot stage {} to {}: {error}",
                spooled.directory.display(),
                staged.display()
            ));
        }
    }
    match std::fs::symlink_metadata(&staged) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            let _ = std::fs::remove_file(&staged);
            return Ok(None);
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("cannot inspect {}: {error}", staged.display()));
        }
    }
    if let Err(error) = std::fs::set_permissions(&staged, Permissions::from_mode(0o700)) {
        let reply_result = if spooled.kind != SpooledKind::RawSubmit {
            write_reply(
                &spooled.directory,
                &SpoolReply::Error {
                    error: format!("cannot prepare {}: {error}", staged.display()),
                },
            )
        } else {
            Ok(())
        };
        let _ = remove_untrusted_dir(&work_dir, &staged, live_cleanup_mode());
        reply_result?;
        return Ok(None);
    }
    Ok(Some(StagedSpool {
        agent: spooled.agent,
        kind: spooled.kind,
        spooled_directory: spooled.directory.clone(),
        staged_directory: staged,
    }))
}

pub fn read_retract(staged: &StagedSpool) -> Result<u64, String> {
    assert!(
        staged.kind == SpooledKind::Retract,
        "read_retract only handles retract spool requests"
    );
    let dir = open_dir_nofollow(&staged.staged_directory)?;
    let bytes = read_staged_regular_at(&dir, &staged.staged_directory, REQUEST_FILE_NAME)?;
    check_only_request(&dir, &staged.staged_directory)?;
    let request: RetractRequest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid retract request: {error}"))?;
    if request.submission == 0 {
        return Err("cannot retract submission 0: submission numbers start at 1".to_owned());
    }
    Ok(request.submission)
}

pub fn read_results(staged: &StagedSpool) -> Result<(), String> {
    assert!(
        staged.kind == SpooledKind::Results,
        "read_results only handles results spool requests"
    );
    let dir = open_dir_nofollow(&staged.staged_directory)?;
    let bytes = read_staged_regular_at(&dir, &staged.staged_directory, REQUEST_FILE_NAME)?;
    check_only_request(&dir, &staged.staged_directory)?;
    let _: ResultsRequest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid results request: {error}"))?;
    Ok(())
}

pub fn read_replace(
    run: &Path,
    staged: &StagedSpool,
    forbid_record_json: bool,
) -> Result<StagedReplace, StageError> {
    assert!(
        staged.kind == SpooledKind::ReplaceSubmit,
        "read_replace only handles replace-submit spool requests"
    );
    let dir = open_dir_nofollow(&staged.staged_directory).map_err(StageError::Rejected)?;
    let bytes = read_staged_regular_at(&dir, &staged.staged_directory, REQUEST_FILE_NAME)
        .map_err(StageError::Rejected)?;
    let request: ReplaceSubmitRequest = serde_json::from_slice(&bytes)
        .map_err(|error| StageError::Rejected(format!("invalid submit request: {error}")))?;
    if request.files.is_empty() {
        return Err(StageError::Rejected(format!(
            "no file was named; use `{SUBMIT_COMMAND} [--replaces <n>]... <file>...`"
        )));
    }
    if request.replaces.is_empty() {
        return Err(StageError::Rejected(
            "replaces list must not be empty".to_owned(),
        ));
    }
    let mut seen_replaces = HashSet::new();
    for &target in &request.replaces {
        if target == 0 {
            return Err(StageError::Rejected(
                "invalid --replaces target 0: submission numbers start at 1".to_owned(),
            ));
        }
        if !seen_replaces.insert(target) {
            return Err(StageError::Rejected(format!(
                "--replaces names submission {target} more than once"
            )));
        }
    }
    let staged_publish = check_attachments_and_stage(
        &work_directory(run),
        &dir,
        &staged.staged_directory,
        staged.agent,
        &request.files,
        forbid_record_json,
        "spool",
    )?;
    Ok(StagedReplace {
        staged: staged_publish,
        replaces: request.replaces,
    })
}

fn write_reply(spooled_dir: &Path, reply: &SpoolReply) -> Result<(), String> {
    if let Some(parent) = spooled_dir.parent() {
        let _ = ensure_owner_rwx_io(parent);
    }
    let Ok(bytes) = serde_json::to_vec(reply) else {
        unreachable!("a spool reply serializes");
    };
    let target = suffixed(spooled_dir, REPLY_SUFFIX);
    let pid = std::process::id();
    let mut retried_chmod = false;
    let (temp, mut file) = loop {
        let seq = REPLY_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = suffixed(
            spooled_dir,
            &format!("{REPLY_TEMP_INFIX}{pid}-{seq}{TEMPORARY_SUFFIX}"),
        );
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) if error.kind() == ErrorKind::PermissionDenied && !retried_chmod => {
                retried_chmod = true;
                if let Some(parent) = spooled_dir.parent() {
                    let _ = ensure_owner_rwx_io(parent);
                }
            }
            Err(error) if error.kind() == ErrorKind::PermissionDenied => return Ok(()),
            Err(error) => {
                return Err(format!("cannot create {}: {error}", candidate.display()));
            }
        }
    };
    if let Err(error) = file.write_all(&bytes) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("cannot write {}: {error}", temp.display()));
    }
    drop(file);
    let rename_result = match std::fs::rename(&temp, &target) {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            if let Some(parent) = spooled_dir.parent() {
                let _ = ensure_owner_rwx_io(parent);
            }
            std::fs::rename(&temp, &target)
        }
        other => other,
    };
    match rename_result {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::IsADirectory
                    | ErrorKind::NotADirectory
                    | ErrorKind::DirectoryNotEmpty
                    | ErrorKind::NotFound
                    | ErrorKind::PermissionDenied
            ) =>
        {
            let _ = std::fs::remove_file(&temp);
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(format!(
                "cannot rename {} to {}: {error}",
                temp.display(),
                target.display()
            ))
        }
    }
}

pub fn finish_staged(run: &Path, staged: &StagedSpool, reply: &SpoolReply) -> Result<(), String> {
    let work_dir = work_directory(run);
    let result = write_reply(&staged.spooled_directory, reply);
    let _ = remove_untrusted_dir(&work_dir, &staged.staged_directory, live_cleanup_mode());
    result
}

pub fn cleanup_staged(run: &Path, staged: &StagedSpool) {
    let work_dir = work_directory(run);
    let _ = remove_untrusted_dir(&work_dir, &staged.staged_directory, live_cleanup_mode());
}

pub fn directories_create(run: &Path, agents: u32) -> Result<(), String> {
    for agent in 1..=agents {
        directory_create(&directory(run, agent))?;
    }
    Ok(())
}
