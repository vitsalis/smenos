use crate::config::{
    AGENTS_DIRECTORY_NAME, BIN_DIRECTORY_NAME, BatonMode, CONFIG_FILE_NAME,
    CONTROL_SOCKET_FILE_NAME, JOURNAL_FILE_NAME, Provider, RECORD_DIRECTORY_NAME, RECORD_FILE_NAME,
    REJECTED_FILE_NAME, SUBMIT_DIRECTORY_NAME, clean_absolute_path, directory_create, files_copy,
};
use crate::events::{Journal, since_epoch};
use crate::fs_safe::{
    CleanupMode, chmod_dir_nofollow, ensure_not_directory_at, ensure_owner_rwx_io,
    is_atomic_write_temp_name, next_untrusted_cleanup_path, open_append_regular_in_dir_nofollow,
    open_dir_nofollow, open_regular_nofollow, proc_fd_child_path, read_dir_at,
    read_regular_at_capped, read_regular_nofollow, read_regular_nofollow_optional,
    remove_agent_tmp_directory, remove_dir_all_safe, remove_proxy_usage_file, remove_untrusted_dir,
    sweep_agent_tmp_quarantines, sweep_quarantined_children, visit_regular_lines_streaming,
    write_atomic_in_dir_nofollow,
};
use crate::proxy::Proxy;
use crate::spool;
use serde_json::Value;
use std::collections::HashSet;
use std::fs::{DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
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
const NATIVE_STATE_RELATIVE_PATH: &str = "state/state.json";
const OWNER_DIR_MODE: u32 = 0o700;
const CONTROL_SOCKET_MODE: u32 = 0o600;
const UNIX_SUN_PATH_LIMIT: usize = 107;
const OUTPUT_TAIL_READ_BYTES_MAX: u64 = 65_536;
const MARKER_READ_BYTES_MAX: u64 = 256;
const SESSION_META_READ_BYTES_MAX: u64 = 4 * 1024 * 1024;
const LIVE_BRIEF_BYTES_MAX: u64 = 1024 * 1024;
const LIVE_TASK_READ_BYTES_MAX: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionLegMarker {
    Unseeded,
    Leg(u64),
}

#[derive(Clone, Default)]
pub(crate) struct LegTaskHints {
    pub(crate) seeded_line: Option<String>,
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

fn session_leg_path(run: &Path, agent: u32) -> PathBuf {
    run.join(AGENTS_DIRECTORY_NAME)
        .join(format!("{SESSION_LEG_FILE_PREFIX}{agent}"))
}

pub(crate) fn read_session_leg(run: &Path, agent: u32) -> Result<Option<SessionLegMarker>, String> {
    let path = session_leg_path(run, agent);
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

fn trace_open(path: &Path) -> std::io::Result<File> {
    let mut trace = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    if trace.metadata()?.len() > 0 {
        let mut last = [0];
        trace.seek(SeekFrom::End(-1))?;
        trace.read_exact(&mut last)?;
        if last != *b"\n" {
            trace.write_all(b"\n")?;
        }
    }
    Ok(trace)
}

pub(crate) fn open_agent_command_io(run: &Path, agent: u32) -> Result<(File, File), String> {
    let session = session_directory(run, agent);
    let session_dir = open_dir_nofollow(&session)?;
    let output = open_append_regular_in_dir_nofollow(&session_dir, &session, OUTPUT_FILE_NAME)?;
    let trace_path = run
        .join(TRACES_DIRECTORY_NAME)
        .join(format!("{agent}.jsonl"));
    let trace = trace_open(&trace_path)
        .map_err(|error| format!("cannot open {}: {error}", trace_path.display()))?;
    Ok((trace, output))
}

pub(crate) fn open_output_tail_handle(
    session_dir: &File,
    session: &Path,
) -> Result<(File, u64), String> {
    let output_fd_path = proc_fd_child_path(session_dir, OUTPUT_FILE_NAME);
    let output = open_regular_nofollow(&output_fd_path)?;
    let output_start = output
        .metadata()
        .map_err(|error| {
            format!(
                "cannot read {}: {error}",
                session.join(OUTPUT_FILE_NAME).display()
            )
        })?
        .len();
    Ok((output, output_start))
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
    if std::fs::symlink_metadata(&submit_root).is_ok() {
        ensure_owner_rwx_io(&submit_root)
            .map_err(|error| format!("cannot prepare {}: {error}", submit_root.display()))?;
        let agent_spool = spool::directory(run, agent);
        remove_untrusted_dir(&submit_root, &agent_spool, CleanupMode::Stopped)?;
        directory_create(&agent_spool)?;
    }
    Ok(())
}

pub(crate) fn retire_session_directory(run: &Path, agent: u32) -> Result<(), String> {
    remove_proxy_usage_file(run, agent)?;
    remove_agent_tmp_directory(run, agent)?;
    remove_dir_all_safe(
        &run.join(AGENT_OVERLAY_DIRECTORY_NAME)
            .join(agent.to_string()),
    )?;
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
        match std::fs::remove_file(&session) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("cannot remove {}: {error}", session.display())),
        }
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

pub(crate) fn write_session_files(
    run: &Path,
    agent: u32,
    next_task: &str,
    prompt: &str,
    session_config: &agent::SessionConfig,
) -> Result<bool, String> {
    let session = session_directory(run, agent);
    let session_dir = open_dir_nofollow(&session)?;
    for name in [CONFIG_FILE_NAME, PROMPT_FILE_NAME, TASK_FILE_NAME] {
        ensure_not_directory_at(&session_dir, &session, name)?;
    }
    let read_limit = (next_task.len() as u64)
        .saturating_add(1)
        .max(LIVE_TASK_READ_BYTES_MAX);
    let changed = match read_regular_at_capped(&session_dir, &session, TASK_FILE_NAME, read_limit)?
    {
        Some(previous) => previous != next_task.as_bytes(),
        None => true,
    };
    let Ok(config_bytes) = serde_json::to_vec(session_config) else {
        unreachable!("validated agent session config serializes to JSON");
    };
    write_atomic_in_dir_nofollow(&session_dir, &session, TASK_FILE_NAME, next_task.as_bytes())?;
    write_atomic_in_dir_nofollow(&session_dir, &session, PROMPT_FILE_NAME, prompt.as_bytes())?;
    write_atomic_in_dir_nofollow(&session_dir, &session, CONFIG_FILE_NAME, &config_bytes)?;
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
        return;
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
    let sub_fd_path = proc_fd_child_path(session_dir, name);
    match open_dir_nofollow(&sub_fd_path) {
        Ok(dir) => Ok(dir),
        Err(first_error) => match DirBuilder::new().mode(OWNER_DIR_MODE).create(&sub_fd_path) {
            Ok(()) => open_dir_nofollow(&sub_fd_path),
            Err(_) => Err(format!(
                "cannot access {}/{name}: {first_error}",
                session.display()
            )),
        },
    }
}

pub(crate) fn prepare_session_for_modify(run: &Path, agent: u32) -> Result<(), String> {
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
    Ok(())
}

pub(crate) fn prepare_session_for_start(run: &Path, agent: u32) -> Result<(File, bool), String> {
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
    let has_journal_entry = read_dir_at(&session_dir, &session)?
        .filter_map(Result::ok)
        .any(|entry| entry.file_name() == AGENT_JOURNAL_FILE_NAME);
    if has_journal_entry {
        let journal_fd_path = proc_fd_child_path(&session_dir, AGENT_JOURNAL_FILE_NAME);
        let _ = open_regular_nofollow(&journal_fd_path)?;
    }
    let _ = open_append_regular_in_dir_nofollow(&session_dir, &session, OUTPUT_FILE_NAME)?;
    Ok((session_dir, has_journal_entry))
}

pub(crate) fn inbox_put_to_session(session: &Path, kind: &str, text: &str) -> Result<(), String> {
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

pub(crate) fn read_existing_task_hints(
    session: &Path,
    baton_mode: BatonMode,
) -> Result<LegTaskHints, String> {
    if !matches!(baton_mode, BatonMode::Seed | BatonMode::Blind) {
        return Ok(LegTaskHints::default());
    }
    let Ok(session_dir) = open_dir_nofollow(session) else {
        return Ok(LegTaskHints::default());
    };
    let Some(bytes) = read_regular_at_capped(
        &session_dir,
        session,
        TASK_FILE_NAME,
        LIVE_TASK_READ_BYTES_MAX,
    )?
    else {
        return Ok(LegTaskHints::default());
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(LegTaskHints::default());
    };
    let mut hints = LegTaskHints::default();
    for line in text.lines() {
        if (baton_mode == BatonMode::Seed
            && line.starts_with("- Your working directory was seeded with "))
            || (baton_mode == BatonMode::Blind
                && line.starts_with(
                    "- Earlier legs of your slot already settled valid findings for key(s): ",
                ))
        {
            hints.seeded_line = Some(line.to_owned());
        }
    }
    Ok(hints)
}

fn session_state_dir_present(session: &Path) -> Result<bool, String> {
    let state_dir = session.join("state");
    match std::fs::symlink_metadata(&state_dir) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(true),
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "{} is a symlink; session state directory must be a directory",
            state_dir.display()
        )),
        Ok(_) => Err(format!(
            "{} is not a directory; session state directory must be a directory",
            state_dir.display()
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("cannot inspect {}: {error}", state_dir.display())),
    }
}

fn session_file_probe(path: &Path) -> Result<Option<PathBuf>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(Some(path.to_path_buf())),
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "{} is a symlink; session state files must be regular files",
            path.display()
        )),
        Ok(metadata) if metadata.file_type().is_dir() => Err(format!(
            "{} is a directory; session state files must be regular files",
            path.display()
        )),
        Ok(_) => Err(format!(
            "{} is not a regular file; session state files must be regular files",
            path.display()
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

pub(crate) fn session_provider(session: &Path) -> Result<Option<Provider>, String> {
    let native_state = if session_state_dir_present(session)? {
        session_file_probe(&session.join(NATIVE_STATE_RELATIVE_PATH))?
    } else {
        None
    };
    let native_config = session_file_probe(&session.join(CONFIG_FILE_NAME))?;
    let Some(path) = native_state.or(native_config) else {
        return Ok(None);
    };
    let bytes = read_regular_nofollow(&path, SESSION_META_READ_BYTES_MAX)?;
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

pub(crate) fn validate_live_brief_file(
    path: &Path,
    accounts_dir: Option<&Path>,
) -> Result<String, String> {
    clean_absolute_path(path, "--brief")?;
    let lmeta = std::fs::symlink_metadata(path).map_err(|error| {
        format!(
            "cannot inspect brief {}: {error}; give a readable UTF-8 file",
            path.display()
        )
    })?;
    if lmeta.file_type().is_symlink() {
        return Err(format!(
            "brief {} is a symlink; give a regular UTF-8 brief file",
            path.display()
        ));
    }
    let canonical = path.canonicalize().map_err(|error| {
        format!(
            "cannot resolve brief {}: {error}; give a readable UTF-8 file",
            path.display()
        )
    })?;
    if let Some(accounts_dir) = accounts_dir {
        let accounts_canonical = accounts_dir
            .canonicalize()
            .unwrap_or_else(|_| accounts_dir.to_path_buf());
        if paths_overlap(path, accounts_dir)
            || paths_overlap(&canonical, accounts_dir)
            || paths_overlap(&canonical, &accounts_canonical)
        {
            return Err(format!(
                "brief {} overlaps the protected accounts directory {}; place briefs outside credential directories",
                path.display(),
                accounts_dir.display()
            ));
        }
    }
    let bytes = read_regular_nofollow(path, LIVE_BRIEF_BYTES_MAX)?;
    let text = String::from_utf8(bytes).map_err(|_| {
        format!(
            "{} is not UTF-8 text; give a readable UTF-8 brief file",
            path.display()
        )
    })?;
    if text.trim().is_empty() {
        return Err(format!(
            "brief {} is blank; write the brief in it",
            path.display()
        ));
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
    let (_, has_trailing_partial) = visit_regular_lines_streaming(&path, |_, _| Ok(()))?;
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
    let listener = UnixListener::bind(&bind_path).map_err(|error| {
        if error.kind() == ErrorKind::InvalidInput {
            format!(
                "cannot bind control socket {}: {error}; move the run directory to a shorter path",
                path.display()
            )
        } else {
            format!("cannot bind control socket {}: {error}", path.display())
        }
    })?;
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

pub(crate) fn remove_control_socket_file(path: &Path) {
    let _ = std::fs::remove_file(path);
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
    let Some((kept_dir, best_files, meta_bytes)) = best else {
        for entry in std::fs::read_dir(&record_dir).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            if entry.file_name() != REJECTED_FILE_NAME {
                remove_dir_all_safe(&entry.path())?;
            }
        }
        return Ok(());
    };
    files_copy(kept_dir, best_files, &staging)?;
    std::fs::write(staging.join(RECORD_FILE_NAME), meta_bytes).map_err(failed)?;
    for name in best_files {
        std::fs::rename(staging.join(name), record_dir.join(name)).map_err(failed)?;
    }
    std::fs::rename(
        staging.join(RECORD_FILE_NAME),
        record_dir.join(RECORD_FILE_NAME),
    )
    .map_err(failed)?;
    for entry in std::fs::read_dir(&record_dir).map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let file_name = entry.file_name();
        if file_name != RECORD_FILE_NAME
            && file_name != REJECTED_FILE_NAME
            && !best_files.iter().any(|name| file_name == name.as_str())
        {
            remove_dir_all_safe(&entry.path())?;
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
