mod archive;

pub(crate) use archive::{
    LegSummaryCarryover, archive_leg_workspace, list_work_inventory,
    read_archived_leg_summary_for_carryover, read_leg_summary_for_carryover,
    write_work_carryover_file,
};

use crate::config::{
    AGENTS_DIRECTORY_NAME, BIN_DIRECTORY_NAME, BatonMode, CONFIG_FILE_NAME,
    CONTROL_SOCKET_FILE_NAME, JOURNAL_FILE_NAME, LEG_BATON_DIRECTORY_NAME,
    PROXY_USAGE_DIRECTORY_NAME, Provider, RECORD_DIRECTORY_NAME, RECORD_FILE_NAME,
    REJECTED_FILE_NAME, SUBMIT_DIRECTORY_NAME, clean_absolute_path, directory_create, files_copy,
};
use crate::events::{Journal, since_epoch};
use crate::fs_safe::{
    CleanupMode, chmod_dir_nofollow, ensure_not_directory_at, ensure_owner_rwx_io,
    is_atomic_write_temp_name, is_real_dir_nofollow, next_untrusted_cleanup_path,
    open_append_regular_in_dir_nofollow, open_dir_in_dir_nofollow_opt, open_dir_nofollow,
    open_regular_in_dir_nofollow, open_regular_in_dir_nofollow_opt, probe_dir_writable_nofollow,
    proc_fd_child_path, read_dir_at, read_regular_at_capped, read_regular_nofollow,
    read_regular_nofollow_optional, remove_agent_tmp_directory, remove_dir_all_safe,
    remove_file_if_exists, remove_untrusted_dir, sweep_agent_tmp_quarantines,
    sweep_quarantined_children, visit_regular_lines_streaming, write_atomic_in_dir_nofollow,
};
use crate::proxy::Proxy;
use crate::spool;
use agent::{SESSION_FILE_BYTES_MAX, open_append_jsonl_nofollow, read_file_bounded};
use serde_json::Value;
use std::collections::HashSet;
use std::fs::{DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

pub const WORK_DIRECTORY_NAME: &str = "work";
pub const AGENT_JOURNAL_FILE_NAME: &str = "journal.jsonl";
pub const INBOX_DIRECTORY_NAME: &str = "inbox";
pub const HOME_DIRECTORY_NAME: &str = "home";
pub const OUTPUT_FILE_NAME: &str = "output";
pub const TRACES_DIRECTORY_NAME: &str = "traces";
pub const PROMPT_FILE_NAME: &str = "prompt.md";
pub const TASK_FILE_NAME: &str = "task.md";
pub const BATON_STAGING_NAME: &str = "baton.tmp";
pub const AGENT_OVERLAY_DIRECTORY_NAME: &str = "agent-overlay";

const SESSION_LEG_FILE_PREFIX: &str = ".leg-";
const SESSION_LEG_UNSEEDED: &str = "unseeded";
const STATE_DIRECTORY_NAME: &str = "state";
const NATIVE_STATE_FILE_NAME: &str = "state.json";
const OWNER_DIR_MODE: u32 = 0o700;
const CONTROL_SOCKET_MODE: u32 = 0o600;
#[cfg(target_os = "linux")]
const UNIX_SUN_PATH_LIMIT: usize = 107;
#[cfg(target_os = "macos")]
const UNIX_SUN_PATH_LIMIT: usize = 104;
const OUTPUT_TAIL_READ_BYTES_MAX: u64 = 65_536;
const MARKER_READ_BYTES_MAX: u64 = 256;
const SESSION_META_READ_BYTES_MAX: u64 = 4 * 1024 * 1024;
pub(crate) const LIVE_BRIEF_BYTES_MAX: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionLegMarker {
    Unseeded,
    Leg(u64),
}

pub(crate) fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

pub(crate) fn resolve_auth_file_identity(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(_) => path.to_path_buf(),
    }
}

pub(crate) fn session_directory(run: &Path, agent: u32) -> PathBuf {
    run.join(AGENTS_DIRECTORY_NAME).join(agent.to_string())
}

pub(crate) fn session_entry_exists(run: &Path, agent: u32) -> Result<bool, String> {
    let session = session_directory(run, agent);
    match std::fs::symlink_metadata(&session) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("cannot inspect {}: {error}", session.display())),
    }
}

pub(crate) fn read_session_leg(run: &Path, agent: u32) -> Result<Option<SessionLegMarker>, String> {
    let path = run
        .join(AGENTS_DIRECTORY_NAME)
        .join(format!("{SESSION_LEG_FILE_PREFIX}{agent}"));
    let Some(bytes) = read_regular_nofollow_optional(&path, MARKER_READ_BYTES_MAX)? else {
        return Ok(None);
    };
    let text =
        std::str::from_utf8(&bytes).map_err(|_| format!("{} is not UTF-8 text", path.display()))?;
    let trimmed = text.trim();
    if trimmed == SESSION_LEG_UNSEEDED {
        return Ok(Some(SessionLegMarker::Unseeded));
    }
    let value: u64 = trimmed.parse().map_err(|_| {
        format!(
            "{} does not hold a valid leg number; remove or restore it",
            path.display()
        )
    })?;
    if value == 0 {
        return Err(format!(
            "{} does not hold a valid leg number; remove or restore it",
            path.display()
        ));
    }
    Ok(Some(SessionLegMarker::Leg(value)))
}

pub(crate) fn write_session_leg(
    run: &Path,
    agent: u32,
    marker: SessionLegMarker,
) -> Result<(), String> {
    let payload = match marker {
        SessionLegMarker::Unseeded => format!("{SESSION_LEG_UNSEEDED}\n"),
        SessionLegMarker::Leg(leg) => {
            assert!(leg >= 1, "active leg numbers start at 1");
            format!("{leg}\n")
        }
    };
    let agents_dir = run.join(AGENTS_DIRECTORY_NAME);
    directory_create(&agents_dir)?;
    ensure_owner_rwx_io(&agents_dir)
        .map_err(|error| format!("cannot prepare {}: {error}", agents_dir.display()))?;
    let dir_fd = open_dir_nofollow(&agents_dir)?;
    let name = format!("{SESSION_LEG_FILE_PREFIX}{agent}");
    write_atomic_in_dir_nofollow(&dir_fd, &agents_dir, &name, payload.as_bytes())
}

pub(crate) fn session_matches_expected_leg(
    run: &Path,
    agent: u32,
    expected_leg: u64,
) -> Result<bool, String> {
    assert!(expected_leg >= 1, "active leg numbers start at 1");
    Ok(read_session_leg(run, agent)?
        .is_none_or(|marker| marker == SessionLegMarker::Leg(expected_leg)))
}

pub(crate) fn trace_file_len(run: &Path, agent: u32) -> u64 {
    let trace_path = run
        .join(TRACES_DIRECTORY_NAME)
        .join(format!("{agent}.jsonl"));
    std::fs::metadata(&trace_path).map_or(0, |meta| meta.len())
}

pub(crate) fn open_agent_command_io(run: &Path, agent: u32) -> Result<(File, File), String> {
    let session = session_directory(run, agent);
    let session_dir = open_dir_nofollow(&session)?;
    let output = open_append_regular_in_dir_nofollow(&session_dir, &session, OUTPUT_FILE_NAME)?;
    let trace_path = run
        .join(TRACES_DIRECTORY_NAME)
        .join(format!("{agent}.jsonl"));
    let trace = open_append_jsonl_nofollow(&trace_path)
        .map_err(|error| format!("cannot open {}: {error}", trace_path.display()))?;
    Ok((trace, output))
}

pub(crate) fn open_output_tail_handle(
    session_dir: &File,
    session: &Path,
) -> Result<(File, u64), String> {
    let (output, meta) = open_regular_in_dir_nofollow(session_dir, session, OUTPUT_FILE_NAME)?;
    Ok((output, meta.len()))
}

pub(crate) fn read_output_last_line(
    output: &mut File,
    output_start: u64,
) -> std::io::Result<Option<String>> {
    let len = output.metadata()?.len();
    if len <= output_start {
        return Ok(None);
    }
    let start = output_start.max(len.saturating_sub(OUTPUT_TAIL_READ_BYTES_MAX));
    output.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    (&*output).take(len - start).read_to_end(&mut bytes)?;
    Ok(bytes
        .split(|byte| *byte == b'\n')
        .rfind(|line| !line.trim_ascii().is_empty())
        .map(|line| String::from_utf8_lossy(line).into_owned()))
}

pub(crate) fn reset_agent_spool_directory(run: &Path, agent: u32) -> Result<(), String> {
    let submit_root = run.join(SUBMIT_DIRECTORY_NAME);
    match std::fs::symlink_metadata(&submit_root) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!("cannot inspect {}: {error}", submit_root.display()));
        }
    }
    ensure_owner_rwx_io(&submit_root)
        .map_err(|error| format!("cannot prepare {}: {error}", submit_root.display()))?;
    let agent_spool = spool::directory(run, agent);
    remove_untrusted_dir(&submit_root, &agent_spool, CleanupMode::Stopped)?;
    directory_create(&agent_spool)
}

pub(crate) fn retire_session_directory(run: &Path, agent: u32) -> Result<(), String> {
    remove_file_if_exists(
        &run.join(PROXY_USAGE_DIRECTORY_NAME)
            .join(format!("{agent}.json")),
    )?;
    remove_agent_tmp_directory(run, agent)?;
    let overlay_root = run.join(AGENT_OVERLAY_DIRECTORY_NAME);
    if is_real_dir_nofollow(&overlay_root)? {
        ensure_owner_rwx_io(&overlay_root)
            .map_err(|error| format!("cannot prepare {}: {error}", overlay_root.display()))?;
        remove_untrusted_dir(
            &overlay_root,
            &overlay_root.join(agent.to_string()),
            CleanupMode::Stopped,
        )?;
    }
    remove_dir_all_safe(&run.join(LEG_BATON_DIRECTORY_NAME).join(agent.to_string()))?;
    let agents_dir = run.join(AGENTS_DIRECTORY_NAME);
    match std::fs::symlink_metadata(&agents_dir) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot inspect {}: {error}", agents_dir.display())),
    }
    ensure_owner_rwx_io(&agents_dir)
        .map_err(|error| format!("cannot prepare {}: {error}", agents_dir.display()))?;
    let session = session_directory(run, agent);
    let meta = match std::fs::symlink_metadata(&session) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot inspect {}: {error}", session.display())),
    };
    if !meta.file_type().is_dir() {
        return remove_file_if_exists(&session);
    }
    let quarantined = next_untrusted_cleanup_path(&agents_dir);
    let renamed = match std::fs::rename(&session, &quarantined) {
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            let _ = chmod_dir_nofollow(&session);
            std::fs::rename(&session, &quarantined)
        }
        other => other,
    };
    match renamed {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "cannot quarantine {} to {}: {error}",
                session.display(),
                quarantined.display()
            ));
        }
    }
    assert!(
        std::fs::symlink_metadata(&session).is_err(),
        "retired session directory {} must be absent",
        session.display()
    );
    remove_untrusted_dir(&agents_dir, &quarantined, CleanupMode::Stopped)
}

pub(crate) fn begin_disk_leg_retirement(
    run: &Path,
    agent: u32,
    old_leg: u64,
) -> Result<u64, String> {
    reset_agent_spool_directory(run, agent)?;
    write_session_leg(run, agent, SessionLegMarker::Leg(old_leg))?;
    Ok(trace_file_len(run, agent))
}

pub(crate) fn finish_disk_leg_retirement(
    run: &Path,
    agent: u32,
    proxy: Option<&Proxy>,
) -> Result<(), String> {
    retire_session_directory(run, agent)?;
    if let Some(proxy) = proxy {
        proxy.reset_agent_usage(agent)?;
    }
    write_session_leg(run, agent, SessionLegMarker::Unseeded)
}

pub(crate) fn sweep_run_quarantines(run: &Path) -> Result<bool, String> {
    let has_agents = sweep_quarantined_children(&run.join(AGENTS_DIRECTORY_NAME))?;
    let _ = sweep_quarantined_children(&run.join(SUBMIT_DIRECTORY_NAME))?;
    let _ = sweep_quarantined_children(&run.join(AGENT_OVERLAY_DIRECTORY_NAME))?;
    sweep_agent_tmp_quarantines(run)?;
    Ok(has_agents)
}

pub(crate) fn sweep_agents_directory(run: &Path, expected_legs: &[u64]) -> Result<(), String> {
    if !sweep_run_quarantines(run)? {
        return Ok(());
    }
    for (index, &expected_leg) in expected_legs.iter().enumerate() {
        let agent = index as u32 + 1;
        if let Some(marker) = read_session_leg(run, agent)?
            && marker != SessionLegMarker::Leg(expected_leg)
        {
            retire_session_directory(run, agent)?;
            reset_agent_spool_directory(run, agent)?;
            write_session_leg(run, agent, SessionLegMarker::Unseeded)?;
        }
    }
    Ok(())
}

pub(crate) fn create_session_subdirs(run: &Path, agent: u32) -> Result<(), String> {
    let session = session_directory(run, agent);
    for name in [
        WORK_DIRECTORY_NAME,
        INBOX_DIRECTORY_NAME,
        HOME_DIRECTORY_NAME,
    ] {
        directory_create(&session.join(name))?;
    }
    Ok(())
}

fn restore_or_remove_in_dir(
    dir: &File,
    display_dir: &Path,
    name: &str,
    previous: Option<&[u8]>,
    existed_before: bool,
) {
    if let Some(bytes) = previous {
        let _ = write_atomic_in_dir_nofollow(dir, display_dir, name, bytes);
    } else if !existed_before {
        let _ = std::fs::remove_file(proc_fd_child_path(dir, name));
    }
}

struct SessionFileWrite<'a> {
    name: &'a str,
    next: &'a [u8],
    previous: Option<&'a [u8]>,
    existed: bool,
}

fn commit_session_files_with(
    session_dir: &File,
    session: &Path,
    files: &[SessionFileWrite<'_>],
    mut write_one: impl FnMut(&File, &Path, &str, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    for (idx, file) in files.iter().enumerate() {
        if let Err(error) = write_one(session_dir, session, file.name, file.next) {
            for prev in files[..idx].iter().rev() {
                restore_or_remove_in_dir(
                    session_dir,
                    session,
                    prev.name,
                    prev.previous,
                    prev.existed,
                );
            }
            return Err(error);
        }
    }
    Ok(())
}

pub(crate) fn validate_task_bytes(next_task: &str) -> Result<(), String> {
    if next_task.len() as u64 > SESSION_FILE_BYTES_MAX {
        return Err(format!(
            "task instructions exceed the {SESSION_FILE_BYTES_MAX}-byte agent session file limit ({} bytes); shorten brief.md, role brief, or slot brief",
            next_task.len()
        ));
    }
    Ok(())
}

pub(crate) fn validate_inbox_bytes(text: &str) -> Result<(), String> {
    if text.len() as u64 > SESSION_FILE_BYTES_MAX {
        return Err(format!(
            "inbox message exceeds the {SESSION_FILE_BYTES_MAX}-byte agent session file limit ({} bytes); shorten --brief or --message",
            text.len()
        ));
    }
    Ok(())
}

pub(crate) fn session_task_differs(
    run: &Path,
    agent: u32,
    next_task: &str,
) -> Result<bool, String> {
    validate_task_bytes(next_task)?;
    let session = session_directory(run, agent);
    let session_dir = open_dir_nofollow(&session)?;
    ensure_not_directory_at(&session_dir, &session, TASK_FILE_NAME)?;
    let read_limit = (next_task.len() as u64)
        .saturating_add(1)
        .max(SESSION_FILE_BYTES_MAX);
    let previous_task = read_regular_at_capped(&session_dir, &session, TASK_FILE_NAME, read_limit)?;
    Ok(match &previous_task {
        Some(previous) => previous.as_slice() != next_task.as_bytes(),
        None => true,
    })
}

pub(crate) fn write_session_files(
    run: &Path,
    agent: u32,
    next_task: &str,
    prompt: &str,
    session_config: &agent::SessionConfig,
) -> Result<bool, String> {
    validate_task_bytes(next_task)?;
    let session = session_directory(run, agent);
    let session_dir = open_dir_nofollow(&session)?;
    for name in [CONFIG_FILE_NAME, PROMPT_FILE_NAME, TASK_FILE_NAME] {
        ensure_not_directory_at(&session_dir, &session, name)?;
    }
    let config_existed =
        std::fs::symlink_metadata(proc_fd_child_path(&session_dir, CONFIG_FILE_NAME)).is_ok();
    let prompt_existed =
        std::fs::symlink_metadata(proc_fd_child_path(&session_dir, PROMPT_FILE_NAME)).is_ok();
    let task_existed =
        std::fs::symlink_metadata(proc_fd_child_path(&session_dir, TASK_FILE_NAME)).is_ok();
    let previous_config = read_regular_at_capped(
        &session_dir,
        &session,
        CONFIG_FILE_NAME,
        SESSION_META_READ_BYTES_MAX,
    )?;
    let previous_prompt = read_regular_at_capped(
        &session_dir,
        &session,
        PROMPT_FILE_NAME,
        SESSION_FILE_BYTES_MAX,
    )?;
    let read_limit = (next_task.len() as u64)
        .saturating_add(1)
        .max(SESSION_FILE_BYTES_MAX);
    let previous_task = read_regular_at_capped(&session_dir, &session, TASK_FILE_NAME, read_limit)?;
    let changed = match &previous_task {
        Some(previous) => previous.as_slice() != next_task.as_bytes(),
        None => true,
    };
    let Ok(config_bytes) = serde_json::to_vec(session_config) else {
        unreachable!("validated agent session config serializes to JSON");
    };
    commit_session_files_with(
        &session_dir,
        &session,
        &[
            SessionFileWrite {
                name: CONFIG_FILE_NAME,
                next: &config_bytes,
                previous: previous_config.as_deref(),
                existed: config_existed,
            },
            SessionFileWrite {
                name: PROMPT_FILE_NAME,
                next: prompt.as_bytes(),
                previous: previous_prompt.as_deref(),
                existed: prompt_existed,
            },
            SessionFileWrite {
                name: TASK_FILE_NAME,
                next: next_task.as_bytes(),
                previous: previous_task.as_deref(),
                existed: task_existed,
            },
        ],
        write_atomic_in_dir_nofollow,
    )?;
    Ok(changed)
}

pub(crate) fn restore_session_files(
    run: &Path,
    agent: u32,
    prompt: &str,
    session_config: &agent::SessionConfig,
) {
    let session = session_directory(run, agent);
    let Ok(session_dir) = open_dir_nofollow(&session) else {
        return;
    };
    let Ok(config_bytes) = serde_json::to_vec(session_config) else {
        unreachable!("validated agent session config serializes to JSON");
    };
    let _ = write_atomic_in_dir_nofollow(&session_dir, &session, CONFIG_FILE_NAME, &config_bytes);
    let _ =
        write_atomic_in_dir_nofollow(&session_dir, &session, PROMPT_FILE_NAME, prompt.as_bytes());
}

fn ensure_session_subdir_at(
    session_dir: &File,
    session: &Path,
    name: &str,
) -> Result<File, String> {
    let display = session.join(name);
    if let Some(dir) = open_dir_in_dir_nofollow_opt(session_dir, session, name)? {
        return Ok(dir);
    }
    let sub_fd_path = proc_fd_child_path(session_dir, name);
    if let Err(create_err) = DirBuilder::new().mode(OWNER_DIR_MODE).create(&sub_fd_path)
        && create_err.kind() != ErrorKind::AlreadyExists
    {
        return Err(format!("cannot create {}: {create_err}", display.display()));
    }
    open_dir_in_dir_nofollow_opt(session_dir, session, name)?
        .ok_or_else(|| format!("cannot access {}: directory disappeared", display.display()))
}

fn open_and_prepare_session_dir(run: &Path, agent: u32) -> Result<(PathBuf, File), String> {
    let session = session_directory(run, agent);
    let session_dir = open_dir_nofollow(&session)?;
    for name in [
        WORK_DIRECTORY_NAME,
        INBOX_DIRECTORY_NAME,
        HOME_DIRECTORY_NAME,
    ] {
        let dir = ensure_session_subdir_at(&session_dir, &session, name)?;
        let _ = read_dir_at(&dir, &session.join(name))?;
    }
    Ok((session, session_dir))
}

pub(crate) fn prepare_session_for_modify(run: &Path, agent: u32) -> Result<(), String> {
    let (session, session_dir) = open_and_prepare_session_dir(run, agent)?;
    let inbox_dir = ensure_session_subdir_at(&session_dir, &session, INBOX_DIRECTORY_NAME)?;
    probe_dir_writable_nofollow(&inbox_dir, &session.join(INBOX_DIRECTORY_NAME))?;
    Ok(())
}

pub(crate) fn prepare_session_for_start(run: &Path, agent: u32) -> Result<(File, bool), String> {
    let (session, session_dir) = open_and_prepare_session_dir(run, agent)?;
    let has_journal_entry =
        open_regular_in_dir_nofollow_opt(&session_dir, &session, AGENT_JOURNAL_FILE_NAME)?
            .is_some();
    let _ = open_append_regular_in_dir_nofollow(&session_dir, &session, OUTPUT_FILE_NAME)?;
    Ok((session_dir, has_journal_entry))
}

pub(crate) fn inbox_put_to_session(session: &Path, kind: &str, text: &str) -> Result<(), String> {
    validate_inbox_bytes(text)?;
    let session_dir = open_dir_nofollow(session)?;
    let inbox = session.join(INBOX_DIRECTORY_NAME);
    let inbox_dir = ensure_session_subdir_at(&session_dir, session, INBOX_DIRECTORY_NAME)?;
    let name = format!("{}-{kind}.md", since_epoch().as_nanos());
    write_atomic_in_dir_nofollow(&inbox_dir, &inbox, &name, text.as_bytes())
}

pub(crate) fn sweep_inbox_atomic_temp_files(session: &Path) {
    let Ok(_session_dir) = open_dir_nofollow(session) else {
        return;
    };
    let inbox = session.join(INBOX_DIRECTORY_NAME);
    let Ok(inbox_dir) = open_dir_nofollow(&inbox) else {
        return;
    };
    if let Ok(entries) = read_dir_at(&inbox_dir, &inbox) {
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string()
                && is_atomic_write_temp_name(&name)
            {
                let child = proc_fd_child_path(&inbox_dir, &name);
                if std::fs::symlink_metadata(&child).is_ok_and(|meta| meta.file_type().is_file()) {
                    let _ = std::fs::remove_file(&child);
                }
            }
        }
    }
}

pub(crate) fn read_existing_seeded_line(
    session: &Path,
    baton_mode: BatonMode,
) -> Result<Option<String>, String> {
    if baton_mode != BatonMode::Seed {
        return Ok(None);
    }
    let session_dir = open_dir_nofollow(session)?;
    let Some(bytes) = read_regular_at_capped(
        &session_dir,
        session,
        TASK_FILE_NAME,
        SESSION_FILE_BYTES_MAX,
    )?
    else {
        return Ok(None);
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(None);
    };
    let mut seeded = None;
    for line in text.lines() {
        if line.starts_with("- Your working directory was seeded with ") {
            seeded = Some(line.to_owned());
        }
    }
    Ok(seeded)
}

fn session_state_dir_open_at(session_dir: &File, session: &Path) -> Result<Option<File>, String> {
    let state_display = session.join(STATE_DIRECTORY_NAME);
    let state_fd_path = proc_fd_child_path(session_dir, STATE_DIRECTORY_NAME);
    match std::fs::symlink_metadata(&state_fd_path) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "{} is a symlink; session state directory must be a directory",
                state_display.display()
            ));
        }
        Ok(_) => {
            return Err(format!(
                "{} is not a directory; session state directory must be a directory",
                state_display.display()
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot inspect {}: {error}",
                state_display.display()
            ));
        }
    }
    open_dir_in_dir_nofollow_opt(session_dir, session, STATE_DIRECTORY_NAME)
}

fn session_file_open_at(
    dir: &File,
    display_dir: &Path,
    name: &str,
) -> Result<Option<(PathBuf, File, u64)>, String> {
    let display = display_dir.join(name);
    let fd_path = proc_fd_child_path(dir, name);
    match std::fs::symlink_metadata(&fd_path) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "{} is a symlink; session state files must be regular files",
                display.display()
            ));
        }
        Ok(metadata) if metadata.file_type().is_dir() => {
            return Err(format!(
                "{} is a directory; session state files must be regular files",
                display.display()
            ));
        }
        Ok(_) => {
            return Err(format!(
                "{} is not a regular file; session state files must be regular files",
                display.display()
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot inspect {}: {error}", display.display())),
    }
    let (file, meta) = open_regular_in_dir_nofollow(dir, display_dir, name)?;
    Ok(Some((display, file, meta.len())))
}

pub(crate) fn session_provider(session: &Path) -> Result<Option<Provider>, String> {
    if !is_real_dir_nofollow(session)? {
        return Ok(None);
    }
    let session_dir = open_dir_nofollow(session)?;
    let native_state = if let Some(state_dir) = session_state_dir_open_at(&session_dir, session)? {
        session_file_open_at(
            &state_dir,
            &session.join(STATE_DIRECTORY_NAME),
            NATIVE_STATE_FILE_NAME,
        )?
    } else {
        None
    };
    let native_config = session_file_open_at(&session_dir, session, CONFIG_FILE_NAME)?;
    let Some((path, file, len)) = native_state.or(native_config) else {
        return Ok(None);
    };
    let bytes = read_file_bounded(
        file,
        len,
        SESSION_META_READ_BYTES_MAX,
        &path.display().to_string(),
    )?;
    let parsed: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} is not valid JSON: {error}", path.display()))?;
    let Some(object) = parsed.as_object() else {
        return Err(format!("{} is not a JSON object", path.display()));
    };
    let provider = match object.get("provider") {
        Some(value) => serde_json::from_value::<Provider>(value.clone())
            .map_err(|error| format!("{} has an invalid provider: {error}", path.display()))?,
        None => Provider::OpenAiResponses,
    };
    Ok(Some(provider))
}

pub(crate) fn validate_brief_file(
    path: &Path,
    accounts_dir: Option<&Path>,
    label: Option<&str>,
    max_bytes: u64,
) -> Result<String, String> {
    if label.is_none() {
        clean_absolute_path(path, "--brief")?;
    }
    let desc = match label {
        Some(label) => format!("{} of {label}", path.display()),
        None => path.display().to_string(),
    };
    let overlap_err = |accounts: &Path| {
        format!(
            "brief {desc} overlaps the protected accounts directory {}; place briefs outside credential directories",
            accounts.display()
        )
    };
    let accounts_canonical = accounts_dir.map(|dir| {
        (
            dir,
            dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()),
        )
    });
    if let Some((accounts, accounts_canon)) = &accounts_canonical {
        if paths_overlap(path, accounts) {
            return Err(overlap_err(accounts));
        }
        if let Ok(canonical) = path.canonicalize()
            && (paths_overlap(&canonical, accounts) || paths_overlap(&canonical, accounts_canon))
        {
            return Err(overlap_err(accounts));
        }
    }
    let bytes = read_regular_nofollow(path, max_bytes).map_err(|error| match label {
        Some(label) => format!("{error}; give {label} a readable UTF-8 brief"),
        None => format!("{error}; give a readable UTF-8 brief file"),
    })?;
    if let Some((accounts, accounts_canon)) = &accounts_canonical {
        let canonical = path
            .canonicalize()
            .map_err(|error| format!("cannot resolve brief {desc}: {error}"))?;
        if paths_overlap(&canonical, accounts) || paths_overlap(&canonical, accounts_canon) {
            return Err(overlap_err(accounts));
        }
    }
    let text = String::from_utf8(bytes).map_err(|_| match label {
        Some(label) => format!(
            "{} is not UTF-8 text; give {label} a readable UTF-8 brief",
            path.display()
        ),
        None => format!(
            "{} is not UTF-8 text; give a readable UTF-8 brief file",
            path.display()
        ),
    })?;
    if text.trim().is_empty() {
        return Err(match label {
            Some(label) => format!(
                "{} is blank; write the brief of {label} in it",
                path.display()
            ),
            None => format!("brief {} is blank; write the brief in it", path.display()),
        });
    }
    Ok(text)
}

pub(crate) fn open_run_dir_for_lock(run: &Path) -> Result<File, String> {
    File::open(run).map_err(|error| format!("cannot open {}: {error}", run.display()))
}

pub(crate) fn lock_run_exclusive(run: &Path, instead: &str) -> Result<File, String> {
    let lock = open_run_dir_for_lock(run)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(format!(
            "a supervisor is already running {}; {instead}",
            run.display()
        )),
        Err(TryLockError::Error(error)) => Err(format!("cannot lock {}: {error}", run.display())),
    }
}

pub(crate) fn try_shared_lock(run: &Path) -> Result<Option<File>, String> {
    let dir = open_run_dir_for_lock(run)?;
    match dir.try_lock_shared() {
        Ok(()) => Ok(Some(dir)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => {
            Err(format!("cannot check lock on {}: {error}", run.display()))
        }
    }
}

pub(crate) fn open_journal_create_new(run: &Path) -> Result<Journal, String> {
    let journal_path = run.join(JOURNAL_FILE_NAME);
    let file = OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(&journal_path)
        .map_err(|error| format!("cannot create {}: {error}", journal_path.display()))?;
    Ok(Journal::new(file))
}

pub(crate) fn open_journal_append(run: &Path) -> Result<Journal, String> {
    let path = run.join(JOURNAL_FILE_NAME);
    if !path.exists() {
        return Err(format!(
            "{} never ran; start it with `smenos run`",
            run.display()
        ));
    }
    let (_, has_trailing_partial) = visit_regular_lines_streaming(&path, |_| Ok(()))?;
    if has_trailing_partial {
        return Err(format!(
            "{} ends inside a line; remove its unfinished last line",
            path.display()
        ));
    }
    let file = OpenOptions::new()
        .append(true)
        .open(&path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    Ok(Journal::new(file))
}

pub(crate) fn link_bin_command(run: &Path, executable: &Path, name: &str) -> Result<(), String> {
    let path = run.join(BIN_DIRECTORY_NAME).join(name);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot replace {}: {error}", path.display())),
    }
    std::os::unix::fs::symlink(executable, &path)
        .map_err(|error| format!("cannot link {}: {error}", path.display()))
}

#[cfg(target_os = "macos")]
const NOHUP_BIN_NAME: &str = "nohup";
#[cfg(target_os = "macos")]
const NOHUP_SHIM_SCRIPT: &[u8] = b"#!/bin/sh\nif [ \"${1-}\" = \"--\" ]; then\n    shift\nfi\nif [ \"$#\" -lt 1 ]; then\n    echo \"usage: nohup utility [arguments]\" >&2\n    exit 127\nfi\ntrap '' HUP\nif [ -t 1 ]; then\n    out=nohup.out\n    [ -w . ] || out=\"${HOME-.}/nohup.out\"\n    exec >>\"$out\" || exit 127\nfi\nif [ -t 2 ]; then\n    exec 2>&1 || exit 127\nfi\nexec \"$@\"\n";

#[cfg(target_os = "macos")]
pub(crate) fn write_macos_nohup_shim(run: &Path) -> Result<(), String> {
    use std::io::Write;
    let bin_dir = run.join(BIN_DIRECTORY_NAME);
    let target = bin_dir.join(NOHUP_BIN_NAME);
    let temp = bin_dir.join(".nohup.tmp");
    let _ = std::fs::remove_file(&temp);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|error| format!("cannot create {}: {error}", temp.display()))?;
    file.write_all(NOHUP_SHIM_SCRIPT)
        .and_then(|()| std::fs::set_permissions(&temp, Permissions::from_mode(0o755)))
        .map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            format!("cannot write {}: {error}", temp.display())
        })?;
    drop(file);
    std::fs::rename(&temp, &target).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        format!("cannot install {}: {error}", target.display())
    })
}

fn file_dev_ino(path: &Path) -> Option<(u64, u64)> {
    std::fs::symlink_metadata(path)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

pub(crate) fn dir_entry_matches_reserved_inode(dir: &Path, name: &str) -> Option<&'static str> {
    let entry_id = file_dev_ino(&dir.join(name))?;
    if file_dev_ino(&dir.join(RECORD_FILE_NAME)) == Some(entry_id) {
        Some("record")
    } else if file_dev_ino(&dir.join(REJECTED_FILE_NAME)) == Some(entry_id) {
        Some("rejected")
    } else {
        None
    }
}

pub(crate) fn create_reserved_record_sentinels(dir: &Path) -> Result<[(u64, u64); 2], String> {
    let create_one = |file_name: &str| -> Result<(u64, u64), String> {
        let path = dir.join(file_name);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
        let meta = file
            .metadata()
            .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
        Ok((meta.dev(), meta.ino()))
    };
    Ok([
        create_one(RECORD_FILE_NAME)?,
        create_one(REJECTED_FILE_NAME)?,
    ])
}

pub(crate) fn classify_existing_target_inode(
    target: &Path,
    sentinels: Option<[(u64, u64); 2]>,
) -> Option<&'static str> {
    let [rec_id, rej_id] = sentinels?;
    let id = file_dev_ino(target)?;
    if id == rec_id {
        Some("record")
    } else if id == rej_id {
        Some("rejected")
    } else {
        None
    }
}

pub(crate) fn remove_reserved_record_sentinels(dir: &Path) -> Result<(), String> {
    remove_file_if_exists(&dir.join(RECORD_FILE_NAME))?;
    remove_file_if_exists(&dir.join(REJECTED_FILE_NAME))
}

fn control_socket_access_path(run_dir: &File, full_path: &Path) -> PathBuf {
    if full_path.as_os_str().as_encoded_bytes().len() < UNIX_SUN_PATH_LIMIT {
        full_path.to_path_buf()
    } else {
        proc_fd_child_path(run_dir, CONTROL_SOCKET_FILE_NAME)
    }
}

pub(crate) fn bind_control_listener(
    run: &Path,
    run_dir: &File,
) -> Result<(UnixListener, PathBuf), String> {
    let path = run.join(CONTROL_SOCKET_FILE_NAME);
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "{} is a symlink; remove it before starting the run",
                path.display()
            ));
        }
        Ok(metadata) if metadata.file_type().is_socket() => match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot remove stale control socket {}: {error}",
                    path.display()
                ));
            }
        },
        Ok(_) => {
            return Err(format!(
                "{} exists and is not a Unix socket; remove it before starting the run",
                path.display()
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!("cannot inspect {}: {error}", path.display()));
        }
    }
    let bind_path = control_socket_access_path(run_dir, &path);
    let listener = UnixListener::bind(&bind_path)
        .map_err(|error| format!("cannot bind control socket {}: {error}", path.display()))?;
    if let Err(error) = std::fs::set_permissions(&path, Permissions::from_mode(CONTROL_SOCKET_MODE))
    {
        let _ = std::fs::remove_file(&path);
        return Err(format!(
            "cannot set permissions on control socket {}: {error}",
            path.display()
        ));
    }
    if let Err(error) = listener.set_nonblocking(true) {
        let _ = std::fs::remove_file(&path);
        return Err(format!(
            "cannot set non-blocking mode on control socket {}: {error}",
            path.display()
        ));
    }
    Ok((listener, path))
}

pub(crate) fn connect_control_stream(run: &Path) -> Result<Option<UnixStream>, String> {
    let socket_path = run.join(CONTROL_SOCKET_FILE_NAME);
    match std::fs::symlink_metadata(&socket_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!(
                "{} is a symlink; refusing to connect",
                socket_path.display()
            ));
        }
        Ok(metadata) if metadata.file_type().is_socket() => {}
        Ok(_) => {
            return Err(format!("{} is not a Unix socket", socket_path.display()));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!("cannot inspect {}: {error}", socket_path.display()));
        }
    }
    let run_dir = open_run_dir_for_lock(run)?;
    let connect_path = control_socket_access_path(&run_dir, &socket_path);
    match UnixStream::connect(&connect_path) {
        Ok(stream) => Ok(Some(stream)),
        Err(error)
            if error.kind() == ErrorKind::NotFound
                || error.kind() == ErrorKind::ConnectionRefused =>
        {
            Ok(None)
        }
        Err(error) => Err(format!(
            "cannot connect to {}: {error}",
            socket_path.display()
        )),
    }
}

pub(crate) fn sync_record_baton_fs(
    run: &Path,
    best: Option<(&Path, &[String], &[u8])>,
) -> Result<(), String> {
    let record_dir = run.join(RECORD_DIRECTORY_NAME);
    directory_create(&record_dir)?;
    let staging = run.join(BATON_STAGING_NAME);
    remove_dir_all_safe(&staging)?;
    let failed = |error| format!("cannot update {}: {error}", record_dir.display());
    let rejected_id = file_dev_ino(&record_dir.join(REJECTED_FILE_NAME));
    let Some((kept_dir, best_files, meta_bytes)) = best else {
        for entry in std::fs::read_dir(&record_dir).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let path = entry.path();
            let is_rejected = entry.file_name() == REJECTED_FILE_NAME
                || (rejected_id.is_some() && file_dev_ino(&path) == rejected_id);
            if !is_rejected {
                remove_dir_all_safe(&path)?;
            }
        }
        return Ok(());
    };
    files_copy(kept_dir, best_files, &staging)?;
    std::fs::write(staging.join(RECORD_FILE_NAME), meta_bytes).map_err(failed)?;
    let record_id = file_dev_ino(&record_dir.join(RECORD_FILE_NAME));
    let target_ids: HashSet<(u64, u64)> = best_files
        .iter()
        .filter_map(|name| file_dev_ino(&record_dir.join(name)))
        .collect();
    for entry in std::fs::read_dir(&record_dir).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let path = entry.path();
        let file_name = entry.file_name();
        let entry_id = file_dev_ino(&path);
        let is_reserved = file_name == RECORD_FILE_NAME
            || file_name == REJECTED_FILE_NAME
            || (record_id.is_some() && entry_id == record_id)
            || (rejected_id.is_some() && entry_id == rejected_id);
        let collides_with_changed_spelling = !is_reserved
            && !best_files.iter().any(|name| file_name == name.as_str())
            && entry_id.is_some_and(|id| target_ids.contains(&id));
        if collides_with_changed_spelling {
            remove_dir_all_safe(&path)?;
        }
    }
    for name in best_files {
        std::fs::rename(staging.join(name), record_dir.join(name)).map_err(failed)?;
    }
    std::fs::rename(
        staging.join(RECORD_FILE_NAME),
        record_dir.join(RECORD_FILE_NAME),
    )
    .map_err(failed)?;
    let updated_record_id = file_dev_ino(&record_dir.join(RECORD_FILE_NAME));
    let updated_rejected_id = file_dev_ino(&record_dir.join(REJECTED_FILE_NAME));
    for entry in std::fs::read_dir(&record_dir).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let path = entry.path();
        let file_name = entry.file_name();
        let entry_id = file_dev_ino(&path);
        let is_reserved = file_name == RECORD_FILE_NAME
            || file_name == REJECTED_FILE_NAME
            || (updated_record_id.is_some() && entry_id == updated_record_id)
            || (updated_rejected_id.is_some() && entry_id == updated_rejected_id);
        if !is_reserved && !best_files.iter().any(|name| file_name == name.as_str()) {
            remove_dir_all_safe(&path)?;
        }
    }
    remove_dir_all_safe(&staging)
}

pub(crate) fn sync_entry_dir_baton_fs(
    run: &Path,
    baton_dir_name: &str,
    meta_file_name: &str,
    meta_bytes: &[u8],
    entries: &[(u64, PathBuf, &[String])],
) -> Result<(), String> {
    let baton_dir = run.join(baton_dir_name);
    directory_create(&baton_dir)?;
    let staging = run.join(BATON_STAGING_NAME);
    remove_dir_all_safe(&staging)?;
    directory_create(&staging)?;
    let failed = |error| format!("cannot update {}: {error}", baton_dir.display());
    let mut active_ids: HashSet<String> = HashSet::with_capacity(entries.len());
    for (id, kept, files) in entries {
        let id_str = id.to_string();
        active_ids.insert(id_str.clone());
        let target_entry_dir = baton_dir.join(&id_str);
        if !target_entry_dir.is_dir() {
            remove_dir_all_safe(&target_entry_dir)?;
            let staged_entry_dir = staging.join(&id_str);
            files_copy(kept, files, &staged_entry_dir)?;
            std::fs::rename(&staged_entry_dir, &target_entry_dir).map_err(failed)?;
        }
    }
    let staged_meta = staging.join(meta_file_name);
    std::fs::write(&staged_meta, meta_bytes).map_err(failed)?;
    std::fs::rename(&staged_meta, baton_dir.join(meta_file_name)).map_err(failed)?;
    for dir_entry in std::fs::read_dir(&baton_dir).map_err(failed)? {
        let dir_entry = dir_entry.map_err(failed)?;
        let name = dir_entry.file_name();
        if name != meta_file_name
            && name != REJECTED_FILE_NAME
            && !name.to_str().is_some_and(|text| active_ids.contains(text))
        {
            remove_dir_all_safe(&dir_entry.path())?;
        }
    }
    remove_dir_all_safe(&staging)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_safe::read_urandom_hex;
    use std::os::unix::fs::symlink;

    fn must<T, E: std::fmt::Display>(result: Result<T, E>, context: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{context}: {error}"),
        }
    }

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(label: &str) -> Self {
            let path = Path::new("/tmp").join(format!(
                "smenos-session-dir-{label}-{}-{}",
                std::process::id(),
                read_urandom_hex(6)
            ));
            must(std::fs::create_dir_all(&path), "create temp root");
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, Permissions::from_mode(0o700));
            let _ = remove_dir_all_safe(&self.0);
        }
    }

    #[test]
    fn reset_agent_spool_directory_errors_on_non_not_found_metadata() {
        let root = TempRoot::new("spool-meta");
        let not_a_dir = root.0.join("run-file");
        must(std::fs::write(&not_a_dir, b"file"), "write run file");
        let err = match reset_agent_spool_directory(&not_a_dir, 1) {
            Ok(()) => panic!("expected error when run path is a regular file"),
            Err(error) => error,
        };
        assert!(err.contains("cannot inspect"), "{err}");
    }

    #[test]
    fn retire_session_directory_rejects_symlinked_agent_overlay_root() {
        let root = TempRoot::new("overlay-sym");
        let run = root.0.join("run");
        let outside = root.0.join("outside-overlay");
        must(std::fs::create_dir_all(&run), "mkdir run");
        must(
            std::fs::create_dir_all(outside.join("1/work")),
            "mkdir outside 1",
        );
        must(
            symlink(&outside, run.join(AGENT_OVERLAY_DIRECTORY_NAME)),
            "symlink agent-overlay",
        );
        let err = match retire_session_directory(&run, 1) {
            Ok(()) => panic!("expected symlinked agent-overlay rejection"),
            Err(error) => error,
        };
        assert!(err.contains("is a symlink"), "{err}");
        assert!(
            outside.join("1/work").is_dir(),
            "retire_session_directory must not follow symlinked agent-overlay"
        );
    }

    #[test]
    fn session_provider_rejects_symlinked_session_directory() {
        let root = TempRoot::new("provider-sym");
        let outside = root.0.join("outside-session");
        must(std::fs::create_dir_all(&outside), "mkdir outside");
        must(
            std::fs::write(
                outside.join(CONFIG_FILE_NAME),
                r#"{"provider":"anthropic"}"#,
            ),
            "write outside config",
        );
        let agents_dir = root.0.join("run/agents");
        must(std::fs::create_dir_all(&agents_dir), "mkdir agents");
        let sym_session = agents_dir.join("1");
        must(symlink(&outside, &sym_session), "symlink session 1");
        let err = match session_provider(&sym_session) {
            Ok(val) => panic!("expected symlinked session rejection, got: {val:?}"),
            Err(error) => error,
        };
        assert!(err.contains("is a symlink"), "{err}");
    }

    #[test]
    fn session_subdir_and_handles_surface_real_errors_without_proc_fd_leak() {
        let root = TempRoot::new("proc-fd-leak");
        let run = root.0.join("run");
        let session = session_directory(&run, 1);
        must(
            std::fs::create_dir_all(session.join(WORK_DIRECTORY_NAME)),
            "mkdir work",
        );
        must(
            std::fs::create_dir_all(session.join(HOME_DIRECTORY_NAME)),
            "mkdir home",
        );
        must(
            std::fs::set_permissions(&session, Permissions::from_mode(0o500)),
            "chmod session 500",
        );
        let modify_err = match prepare_session_for_modify(&run, 1) {
            Ok(()) => panic!("expected PermissionDenied creating inbox in 0500 session"),
            Err(error) => error,
        };
        must(
            std::fs::set_permissions(&session, Permissions::from_mode(0o700)),
            "restore session 700",
        );
        assert!(
            !modify_err.contains("/proc/self/fd/") && !modify_err.contains("/.vol/"),
            "must not leak descriptor path: {modify_err}"
        );
        assert!(
            modify_err.contains("Permission denied") || modify_err.contains("cannot create"),
            "expected real create error instead of stale ENOENT: {modify_err}"
        );

        must(
            std::fs::create_dir_all(session.join(INBOX_DIRECTORY_NAME)),
            "mkdir inbox",
        );
        let target = root.0.join("outside.txt");
        must(std::fs::write(&target, b"x"), "write outside");
        must(
            symlink(&target, session.join(OUTPUT_FILE_NAME)),
            "symlink output",
        );
        let session_dir = must(open_dir_nofollow(&session), "open session dir");
        let tail_err = match open_output_tail_handle(&session_dir, &session) {
            Ok(_) => panic!("expected symlink output rejection"),
            Err(error) => error,
        };
        assert!(
            !tail_err.contains("/proc/self/fd/") && !tail_err.contains("/.vol/"),
            "open_output_tail_handle must not leak descriptor path: {tail_err}"
        );
        assert!(tail_err.contains("not a regular file"), "{tail_err}");

        must(
            std::fs::remove_file(session.join(OUTPUT_FILE_NAME)),
            "rm output link",
        );
        must(
            symlink(&target, session.join(AGENT_JOURNAL_FILE_NAME)),
            "symlink journal",
        );
        let start_err = match prepare_session_for_start(&run, 1) {
            Ok(_) => panic!("expected symlink journal rejection"),
            Err(error) => error,
        };
        assert!(
            !start_err.contains("/proc/self/fd/") && !start_err.contains("/.vol/"),
            "prepare_session_for_start must not leak descriptor path: {start_err}"
        );
        assert!(start_err.contains("not a regular file"), "{start_err}");

        must(
            std::fs::remove_file(session.join(AGENT_JOURNAL_FILE_NAME)),
            "rm journal link",
        );
        let (_, has_journal) = must(prepare_session_for_start(&run, 1), "fresh session start");
        assert!(!has_journal);

        must(
            symlink(
                root.0.join("missing-target.jsonl"),
                session.join(AGENT_JOURNAL_FILE_NAME),
            ),
            "dangling symlink journal",
        );
        let dangling_err = match prepare_session_for_start(&run, 1) {
            Ok(_) => panic!("expected dangling symlink journal rejection"),
            Err(error) => error,
        };
        assert!(
            !dangling_err.contains("/proc/self/fd/") && !dangling_err.contains("/.vol/"),
            "dangling symlink must not leak descriptor path: {dangling_err}"
        );
        assert!(
            dangling_err.contains("not a regular file"),
            "{dangling_err}"
        );

        must(
            std::fs::remove_file(session.join(AGENT_JOURNAL_FILE_NAME)),
            "rm dangling journal link",
        );
        must(
            std::fs::create_dir(session.join(AGENT_JOURNAL_FILE_NAME)),
            "mkdir journal dir",
        );
        let dir_err = match prepare_session_for_start(&run, 1) {
            Ok(_) => panic!("expected directory journal rejection"),
            Err(error) => error,
        };
        assert!(dir_err.contains("not a regular file"), "{dir_err}");

        must(
            std::fs::remove_dir(session.join(AGENT_JOURNAL_FILE_NAME)),
            "rmdir journal dir",
        );
        must(
            std::fs::write(session.join(AGENT_JOURNAL_FILE_NAME), b"{}\n"),
            "write regular journal",
        );
        let (_, has_journal) = must(prepare_session_for_start(&run, 1), "existing session start");
        assert!(has_journal);
    }

    #[test]
    fn commit_session_files_rolls_back_prior_writes_and_preserves_task_md() {
        let root = TempRoot::new("rollback");
        let run = root.0.join("run");
        let session = session_directory(&run, 1);
        must(std::fs::create_dir_all(&session), "mkdir session");
        must(
            std::fs::write(session.join(CONFIG_FILE_NAME), b"old-cfg"),
            "write old cfg",
        );
        must(
            std::fs::write(session.join(PROMPT_FILE_NAME), b"old-prompt"),
            "write old prompt",
        );
        must(
            std::fs::write(session.join(TASK_FILE_NAME), b"old-task"),
            "write old task",
        );

        let dir = must(open_dir_nofollow(&session), "open session");
        let entries = [
            SessionFileWrite {
                name: CONFIG_FILE_NAME,
                next: b"new-cfg",
                previous: Some(b"old-cfg"),
                existed: true,
            },
            SessionFileWrite {
                name: PROMPT_FILE_NAME,
                next: b"new-prompt",
                previous: Some(b"old-prompt"),
                existed: true,
            },
            SessionFileWrite {
                name: TASK_FILE_NAME,
                next: b"new-task",
                previous: Some(b"old-task"),
                existed: true,
            },
        ];
        let fail_prompt =
            commit_session_files_with(&dir, &session, &entries, |d, disp, name, bytes| {
                if name == PROMPT_FILE_NAME {
                    return Err("injected prompt failure".to_owned());
                }
                write_atomic_in_dir_nofollow(d, disp, name, bytes)
            });
        assert!(fail_prompt.is_err());
        assert_eq!(
            must(std::fs::read(session.join(CONFIG_FILE_NAME)), "read cfg"),
            b"old-cfg"
        );
        assert_eq!(
            must(std::fs::read(session.join(PROMPT_FILE_NAME)), "read prompt"),
            b"old-prompt"
        );
        assert_eq!(
            must(std::fs::read(session.join(TASK_FILE_NAME)), "read task"),
            b"old-task"
        );

        let fail_task =
            commit_session_files_with(&dir, &session, &entries, |d, disp, name, bytes| {
                if name == TASK_FILE_NAME {
                    return Err("injected task failure".to_owned());
                }
                write_atomic_in_dir_nofollow(d, disp, name, bytes)
            });
        assert!(fail_task.is_err());
        assert_eq!(
            must(std::fs::read(session.join(CONFIG_FILE_NAME)), "read cfg"),
            b"old-cfg"
        );
        assert_eq!(
            must(std::fs::read(session.join(PROMPT_FILE_NAME)), "read prompt"),
            b"old-prompt"
        );
        assert_eq!(
            must(std::fs::read(session.join(TASK_FILE_NAME)), "read task"),
            b"old-task"
        );
    }
}
