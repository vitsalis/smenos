#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64",
)))]
compile_error!(
    "linux O_DIRECTORY/O_NOFOLLOW/O_NONBLOCK/O_PATH constants are only verified for these target_arch values"
);

use crate::config::PROXY_USAGE_DIRECTORY_NAME;
use crate::judge::POLL_PAUSE;
use std::fmt::Write as _;
use std::fs::{DirBuilder, File, OpenOptions, Permissions, ReadDir};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const OWNER_RWX_MODE: u32 = 0o700;
const PERMISSION_MASK: u32 = 0o7777;
const ANY_EXECUTE_BITS: u32 = 0o111;
const AGENT_TMP_DIRECTORY_NAME: &str = "agent-tmp";
const DEV_URANDOM: &str = "/dev/urandom";
const UNTRUSTED_CLEANUP_PREFIX: &str = "cleanup-";
const SAFE_CLEANUP_PREFIX: &str = ".cleanup-";
pub const ATOMIC_WRITE_TEMP_PREFIX: &str = ".smenos-tmp-";
const CLEANUP_RETRIES: usize = 4;

#[cfg(any(
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64",
))]
const O_DIRECTORY: i32 = 0o40_000;
#[cfg(not(any(
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64",
)))]
const O_DIRECTORY: i32 = 0o200_000;
#[cfg(any(
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64",
))]
const O_NOFOLLOW: i32 = 0o100_000;
#[cfg(not(any(
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64",
)))]
const O_NOFOLLOW: i32 = 0o400_000;
const O_NONBLOCK: i32 = 0o4_000;
const O_CLOEXEC: i32 = 0o2_000_000;
const O_PATH: i32 = 0o10_000_000;
const ELOOP: i32 = 40;

static UNTRUSTED_CLEANUP_COUNTER: AtomicU64 = AtomicU64::new(0);
static SAFE_CLEANUP_COUNTER: AtomicU64 = AtomicU64::new(0);
static WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) enum CleanupMode {
    Live { deadline: Instant },
    Stopped,
}

pub(crate) fn live_cleanup_mode() -> CleanupMode {
    CleanupMode::Live {
        deadline: Instant::now() + POLL_PAUSE,
    }
}

fn next_cleanup_path(staging_dir: &Path, prefix: &str, counter: &AtomicU64) -> PathBuf {
    let seq = counter.fetch_add(1, Ordering::Relaxed);
    staging_dir.join(format!("{prefix}{}-{seq}", std::process::id()))
}

pub(crate) fn next_untrusted_cleanup_path(work_dir: &Path) -> PathBuf {
    next_cleanup_path(
        work_dir,
        UNTRUSTED_CLEANUP_PREFIX,
        &UNTRUSTED_CLEANUP_COUNTER,
    )
}

pub(crate) fn is_untrusted_cleanup_name(name: &str) -> bool {
    name.starts_with(UNTRUSTED_CLEANUP_PREFIX)
}

pub(crate) fn proc_fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub(crate) fn proc_fd_child_path(dir: &File, name: &str) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}/{name}", dir.as_raw_fd()))
}

pub(crate) fn has_control_char(value: &str) -> bool {
    value.chars().any(|character| {
        character.is_control() || character == '\u{2028}' || character == '\u{2029}'
    })
}

pub(crate) fn validate_filename(name: &str) -> Result<(), String> {
    if name.is_empty() || has_control_char(name) {
        return Err(format!(
            "file name {name:?} is empty or contains control characters"
        ));
    }
    if name.contains('/') {
        return Err(format!(
            "file name {name:?} must be a single file name without directory separators"
        ));
    }
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(format!(
            "file name {name:?} must be a single file name without directory separators"
        )),
    }
}

fn open_dir_path_nofollow_io(path: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_PATH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        .open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(ELOOP) || error.kind() == ErrorKind::NotADirectory {
                std::io::Error::new(
                    ErrorKind::InvalidInput,
                    format!("{} is not a directory", path.display()),
                )
            } else {
                error
            }
        })?;
    let meta = file.metadata()?;
    if !meta.file_type().is_dir() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} is not a directory", path.display()),
        ));
    }
    Ok(file)
}

pub(crate) fn ensure_owner_rwx_io(path: &Path) -> std::io::Result<()> {
    let file = open_dir_path_nofollow_io(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_dir() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} is not a directory", path.display()),
        ));
    }
    let mode = meta.permissions().mode() & PERMISSION_MASK;
    if mode & OWNER_RWX_MODE != OWNER_RWX_MODE {
        std::fs::set_permissions(
            proc_fd_path(&file),
            Permissions::from_mode(mode | OWNER_RWX_MODE),
        )?;
    }
    Ok(())
}

pub(crate) fn open_dir_nofollow(path: &Path) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.file_type().is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    Ok(file)
}

fn open_dir_nofollow_optional(path: &Path) -> Result<Option<File>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error)
            if error.raw_os_error() == Some(ELOOP) || error.kind() == ErrorKind::NotADirectory =>
        {
            return Err(format!("{} is not a directory", path.display()));
        }
        Err(error) => return Err(format!("cannot open {}: {error}", path.display())),
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.file_type().is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    Ok(Some(file))
}

pub(crate) fn chmod_dir_nofollow(path: &Path) -> Result<(), String> {
    let file = open_dir_path_nofollow_io(path)
        .map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    let mode = meta.permissions().mode() & PERMISSION_MASK;
    if mode & OWNER_RWX_MODE != OWNER_RWX_MODE {
        std::fs::set_permissions(proc_fd_path(&file), Permissions::from_mode(OWNER_RWX_MODE))
            .map_err(|error| format!("cannot chmod {}: {error}", path.display()))?;
    }
    Ok(())
}

pub(crate) fn ensure_dir_exists(path: &Path) -> Result<(), String> {
    DirBuilder::new()
        .recursive(true)
        .mode(OWNER_RWX_MODE)
        .create(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    let _dir = open_dir_nofollow(path)?;
    Ok(())
}

pub(crate) fn remove_file_if_exists(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot remove {}: {error}", path.display())),
    }
}

pub(crate) fn remove_proxy_usage_file(run: &Path, agent: u32) -> Result<(), String> {
    let path = run
        .join(PROXY_USAGE_DIRECTORY_NAME)
        .join(format!("{agent}.json"));
    remove_file_if_exists(&path)
}

pub(crate) fn read_dir_at(dir: &File, display_dir: &Path) -> Result<ReadDir, String> {
    std::fs::read_dir(proc_fd_path(dir))
        .map_err(|error| format!("cannot read {}: {error}", display_dir.display()))
}

pub(crate) fn open_regular_nofollow(path: &Path) -> Result<File, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(ELOOP) {
                format!("{} is not a regular file", path.display())
            } else {
                format!("cannot open {}: {error}", path.display())
            }
        })?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok(file)
}

pub(crate) fn open_agent_journal_nofollow(path: &Path) -> Result<Option<(File, u64)>, String> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Some(name) = path.file_name().and_then(|raw| raw.to_str()) else {
        return Err(format!(
            "{} does not have a UTF-8 file name",
            path.display()
        ));
    };
    validate_filename(name)?;
    let Some(dir) = open_dir_nofollow_optional(parent)? else {
        return Ok(None);
    };
    let entry_path = proc_fd_child_path(&dir, name);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(&entry_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(ELOOP) => {
            return Err(format!(
                "{} is a symlink, not a regular file; replace the agent session with `smenos replace`",
                path.display()
            ));
        }
        Err(error) => return Err(format!("cannot open {}: {error}", path.display())),
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "{} is not a regular file; replace the agent session with `smenos replace`",
            path.display()
        ));
    }
    Ok(Some((file, metadata.len())))
}

pub(crate) fn agent_journal_len_nofollow(path: &Path) -> Result<u64, String> {
    Ok(open_agent_journal_nofollow(path)?.map_or(0, |(_, len)| len))
}

pub(crate) fn read_optional_regular_nofollow(
    path: &Path,
    limit: u64,
) -> Result<Option<Vec<u8>>, String> {
    let Some((file, len)) = open_agent_journal_nofollow(path)? else {
        return Ok(None);
    };
    if len > limit {
        return Err(format!(
            "{} exceeds the {limit}-byte limit ({len} bytes)",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{} exceeds the {limit}-byte limit", path.display()));
    }
    Ok(Some(bytes))
}

pub(crate) fn read_regular_nofollow(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let file = open_regular_nofollow(path)?;
    let length = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?
        .len();
    if length > limit {
        return Err(format!(
            "{} exceeds the {limit}-byte limit ({length} bytes)",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{} exceeds the {limit}-byte limit", path.display()));
    }
    Ok(bytes)
}

pub(crate) fn read_regular_nofollow_optional(
    path: &Path,
    limit: u64,
) -> Result<Option<Vec<u8>>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(ELOOP) => {
            return Err(format!("{} is not a regular file", path.display()));
        }
        Err(error) => return Err(format!("cannot open {}: {error}", path.display())),
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let length = metadata.len();
    if length > limit {
        return Err(format!(
            "{} exceeds the {limit}-byte limit ({length} bytes)",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{} exceeds the {limit}-byte limit", path.display()));
    }
    Ok(Some(bytes))
}

pub(crate) fn read_regular_capped(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK | O_CLOEXEC)
        .open(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let length = metadata.len();
    if length > limit {
        return Err(format!(
            "{} exceeds the {limit}-byte limit ({length} bytes)",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{} exceeds the {limit}-byte limit", path.display()));
    }
    Ok(bytes)
}

const STREAM_JOURNAL_LINE_BYTES_MAX: usize = 4 * 1024 * 1024;

pub(crate) fn visit_regular_lines_streaming(
    path: &Path,
    mut on_line: impl FnMut(usize, &str) -> Result<(), String>,
) -> Result<(u64, bool), String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK | O_CLOEXEC)
        .open(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let mut reader = std::io::BufReader::with_capacity(65_536, file);
    let mut line_buf: Vec<u8> = Vec::new();
    let mut line_no: usize = 1;
    let mut complete_bytes: u64 = 0;
    loop {
        let consumed = {
            let chunk = std::io::BufRead::fill_buf(&mut reader)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
            if chunk.is_empty() {
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                if line_buf.len().saturating_add(pos) > STREAM_JOURNAL_LINE_BYTES_MAX {
                    return Err(format!(
                        "{} line {line_no} exceeds the {STREAM_JOURNAL_LINE_BYTES_MAX}-byte line limit",
                        path.display()
                    ));
                }
                let raw_line = if line_buf.is_empty() {
                    &chunk[..pos]
                } else {
                    line_buf.extend_from_slice(&chunk[..pos]);
                    line_buf.as_slice()
                };
                let text = std::str::from_utf8(raw_line)
                    .map_err(|_| format!("{} is not UTF-8 text", path.display()))?;
                on_line(line_no, text)?;
                complete_bytes = complete_bytes.saturating_add(raw_line.len() as u64 + 1);
                line_buf.clear();
                line_no = line_no.saturating_add(1);
                pos + 1
            } else {
                let chunk_len = chunk.len();
                if line_buf.len().saturating_add(chunk_len) > STREAM_JOURNAL_LINE_BYTES_MAX {
                    return Err(format!(
                        "{} line {line_no} exceeds the {STREAM_JOURNAL_LINE_BYTES_MAX}-byte line limit",
                        path.display()
                    ));
                }
                line_buf.extend_from_slice(chunk);
                chunk_len
            }
        };
        std::io::BufRead::consume(&mut reader, consumed);
    }
    if !line_buf.is_empty() {
        let _ = std::str::from_utf8(&line_buf)
            .map_err(|_| format!("{} is not UTF-8 text", path.display()))?;
    }
    Ok((complete_bytes, !line_buf.is_empty()))
}

pub(crate) fn ensure_not_directory_at(
    dir: &File,
    display_dir: &Path,
    name: &str,
) -> Result<(), String> {
    validate_filename(name)?;
    let entry_path = proc_fd_child_path(dir, name);
    match std::fs::symlink_metadata(&entry_path) {
        Ok(meta) if meta.file_type().is_dir() => Err(format!(
            "{} in {} is a directory; session files must not be directories",
            name,
            display_dir.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "cannot inspect {} in {}: {error}",
            name,
            display_dir.display()
        )),
    }
}

pub(crate) fn read_regular_at_capped(
    dir: &File,
    display_dir: &Path,
    name: &str,
    limit: u64,
) -> Result<Option<Vec<u8>>, String> {
    validate_filename(name)?;
    let entry_path = proc_fd_child_path(dir, name);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(&entry_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(ELOOP) => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot open {name} in {}: {error}",
                display_dir.display()
            ));
        }
    };
    let metadata = file.metadata().map_err(|error| {
        format!(
            "cannot inspect {name} in {}: {error}",
            display_dir.display()
        )
    })?;
    if !metadata.file_type().is_file() || metadata.len() > limit {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {name} in {}: {error}", display_dir.display()))?;
    if bytes.len() as u64 > limit {
        return Ok(None);
    }
    Ok(Some(bytes))
}

pub(crate) fn is_atomic_write_temp_name(name: &str) -> bool {
    name.starts_with(ATOMIC_WRITE_TEMP_PREFIX)
}

pub fn file_write_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let (temp, mut file) = loop {
        let seq = WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!("{ATOMIC_WRITE_TEMP_PREFIX}{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "cannot create temporary file in {}: {error}",
                    parent.display()
                ));
            }
        }
    };
    if let Err(error) = file.write_all(contents).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&temp);
        return Err(format!("cannot write {}: {error}", path.display()));
    }
    drop(file);
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("cannot write {}: {error}", path.display()));
    }
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub(crate) fn write_atomic_in_dir_nofollow(
    dir: &File,
    display_dir: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<(), String> {
    validate_filename(name)?;
    let pid = std::process::id();
    let (tmp_path, mut file) = loop {
        let seq = WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!("{ATOMIC_WRITE_TEMP_PREFIX}{pid}-{seq}");
        let candidate = proc_fd_child_path(dir, &tmp_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "cannot create temporary file in {}: {error}",
                    display_dir.display()
                ));
            }
        }
    };
    let target_path = proc_fd_child_path(dir, name);
    if let Err(error) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "cannot write {name} in {}: {error}",
            display_dir.display()
        ));
    }
    drop(file);
    if let Err(error) = std::fs::rename(&tmp_path, &target_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "cannot replace {name} in {}: {error}",
            display_dir.display()
        ));
    }
    let _ = dir.sync_all();
    Ok(())
}

pub(crate) fn open_append_regular_in_dir_nofollow(
    dir: &File,
    display_dir: &Path,
    name: &str,
) -> Result<File, String> {
    validate_filename(name)?;
    let entry_path = proc_fd_child_path(dir, name);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(&entry_path)
        .map_err(|error| {
            if error.raw_os_error() == Some(ELOOP) {
                format!("{name} in {} is a symlink", display_dir.display())
            } else {
                format!("cannot open {name} in {}: {error}", display_dir.display())
            }
        })?;
    let metadata = file.metadata().map_err(|error| {
        format!(
            "cannot inspect {name} in {}: {error}",
            display_dir.display()
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "{name} in {} is not a regular file",
            display_dir.display()
        ));
    }
    Ok(file)
}

pub(crate) fn open_staged_regular_at(
    dir: &File,
    display_dir: &Path,
    name: &str,
) -> Result<File, String> {
    validate_filename(name)?;
    let entry_path = proc_fd_child_path(dir, name);
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(&entry_path)
        .map_err(|error| {
            if error.raw_os_error() == Some(ELOOP) {
                format!("{name} in {} is not a regular file", display_dir.display())
            } else {
                format!("cannot open {name} in {}: {error}", display_dir.display())
            }
        })?;
    let metadata = file.metadata().map_err(|error| {
        format!(
            "cannot inspect {name} in {}: {error}",
            display_dir.display()
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(format!(
            "{name} in {} is not a regular file",
            display_dir.display()
        ));
    }
    if metadata.nlink() != 1 {
        return Err(format!(
            "{name} in {} is not a single-link regular file",
            display_dir.display()
        ));
    }
    Ok(file)
}

pub(crate) fn read_staged_regular_at(
    dir: &File,
    display_dir: &Path,
    name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let file = open_staged_regular_at(dir, display_dir, name)?;
    let len = file
        .metadata()
        .map_err(|error| {
            format!(
                "cannot inspect {name} in {}: {error}",
                display_dir.display()
            )
        })?
        .len();
    let limit = max_bytes as u64;
    if len > limit {
        return Err(format!(
            "{name} in {} exceeds the {max_bytes}-byte limit ({len} bytes)",
            display_dir.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {name} in {}: {error}", display_dir.display()))?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "{name} in {} exceeds the {max_bytes}-byte limit",
            display_dir.display()
        ));
    }
    Ok(bytes)
}

fn remove_tree_nofollow(
    staging_dir: &Path,
    root: &Path,
    prefix: &str,
    counter: &AtomicU64,
    deadline: Option<Instant>,
) -> Result<(), String> {
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, retries)) = stack.pop() {
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            return Err(format!(
                "deferred cleaning {}: live cleanup budget elapsed",
                dir.display()
            ));
        }
        let meta = match std::fs::symlink_metadata(&dir) {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot inspect {}: {error}", dir.display())),
        };
        if !meta.file_type().is_dir() {
            remove_file_if_exists(&dir)?;
            continue;
        }
        if let Err(chmod_err) = chmod_dir_nofollow(&dir) {
            match std::fs::symlink_metadata(&dir) {
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Ok(changed) if !changed.file_type().is_dir() => {
                    remove_file_if_exists(&dir)?;
                    continue;
                }
                _ if retries < CLEANUP_RETRIES => {
                    stack.push((dir, retries + 1));
                    continue;
                }
                _ => return Err(chmod_err),
            }
        }
        let dir_fd = match open_dir_nofollow(&dir) {
            Ok(fd) => fd,
            Err(open_err) => match std::fs::symlink_metadata(&dir) {
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Ok(changed) if !changed.file_type().is_dir() => {
                    remove_file_if_exists(&dir)?;
                    continue;
                }
                _ if retries < CLEANUP_RETRIES => {
                    stack.push((dir, retries + 1));
                    continue;
                }
                _ => return Err(open_err),
            },
        };
        let entries = match read_dir_at(&dir_fd, &dir) {
            Ok(entries) => entries,
            Err(_) if retries < CLEANUP_RETRIES => {
                stack.push((dir, retries + 1));
                continue;
            }
            Err(error) => return Err(error),
        };
        let fd_base = proc_fd_path(&dir_fd);
        let mut quarantined_any = false;
        let mut hit_transient = false;
        let mut newly_quarantined: Vec<PathBuf> = Vec::new();
        for entry in entries {
            if deadline.is_some_and(|limit| Instant::now() >= limit) {
                return Err(format!(
                    "deferred cleaning {}: live cleanup budget elapsed",
                    dir.display()
                ));
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("cannot read {}: {error}", dir.display())),
            };
            let child_name = entry.file_name();
            let child_fd_path = fd_base.join(&child_name);
            let child_display = dir.join(&child_name);
            let is_dir = match std::fs::symlink_metadata(&child_fd_path) {
                Ok(child_meta) => child_meta.file_type().is_dir(),
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(format!(
                        "cannot inspect {}: {error}",
                        child_display.display()
                    ));
                }
            };
            let needs_quarantine = if is_dir {
                true
            } else {
                match std::fs::remove_file(&child_fd_path) {
                    Ok(()) => false,
                    Err(error) if error.kind() == ErrorKind::NotFound => false,
                    Err(error)
                        if matches!(
                            error.kind(),
                            ErrorKind::IsADirectory | ErrorKind::PermissionDenied
                        ) =>
                    {
                        true
                    }
                    Err(error) => {
                        return Err(format!(
                            "cannot remove {}: {error}",
                            child_display.display()
                        ));
                    }
                }
            };
            if needs_quarantine {
                if !quarantined_any && retries >= CLEANUP_RETRIES {
                    return Err(format!(
                        "cannot finish cleaning {}: directory kept changing",
                        dir.display()
                    ));
                }
                let quarantined = next_cleanup_path(staging_dir, prefix, counter);
                let moved = match std::fs::rename(&child_fd_path, &quarantined) {
                    Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                        let _ = chmod_dir_nofollow(&dir);
                        let _ = ensure_owner_rwx_io(staging_dir);
                        if chmod_dir_nofollow(&child_fd_path).is_ok() {
                            std::fs::rename(&child_fd_path, &quarantined)
                        } else if std::fs::remove_file(&child_fd_path).is_ok() {
                            continue;
                        } else {
                            match std::fs::remove_dir(&child_fd_path) {
                                Ok(()) => continue,
                                Err(rm_err) if rm_err.kind() == ErrorKind::NotFound => continue,
                                Err(_) => Err(error),
                            }
                        }
                    }
                    other => other,
                };
                match moved {
                    Ok(()) => {
                        quarantined_any = true;
                        newly_quarantined.push(quarantined);
                    }
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error)
                        if error.kind() == ErrorKind::PermissionDenied
                            && retries < CLEANUP_RETRIES =>
                    {
                        hit_transient = true;
                    }
                    Err(error) => {
                        return Err(format!(
                            "cannot quarantine {} to {}: {error}",
                            child_display.display(),
                            quarantined.display()
                        ));
                    }
                }
            }
        }
        drop(dir_fd);
        if quarantined_any {
            for quarantined in newly_quarantined {
                stack.push((quarantined, 0));
            }
            stack.push((dir, retries + 1));
            continue;
        }
        if hit_transient {
            stack.push((dir, retries + 1));
            continue;
        }
        match std::fs::remove_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::DirectoryNotEmpty | ErrorKind::PermissionDenied
                ) && retries < CLEANUP_RETRIES =>
            {
                stack.push((dir, retries + 1));
            }
            Err(error) => return Err(format!("cannot remove {}: {error}", dir.display())),
        }
    }
    Ok(())
}

pub(crate) fn remove_untrusted_dir(
    work_dir: &Path,
    root: &Path,
    mode: CleanupMode,
) -> Result<(), String> {
    assert_eq!(
        root.parent(),
        Some(work_dir),
        "untrusted cleanup target must be a direct child of its work directory"
    );
    let deadline = match mode {
        CleanupMode::Live { deadline } => Some(deadline),
        CleanupMode::Stopped => None,
    };
    remove_tree_nofollow(
        work_dir,
        root,
        UNTRUSTED_CLEANUP_PREFIX,
        &UNTRUSTED_CLEANUP_COUNTER,
        deadline,
    )
}

pub(crate) fn remove_dir_all_safe(path: &Path) -> Result<(), String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    };
    if !meta.file_type().is_dir() {
        return remove_file_if_exists(path);
    }
    let Some(parent) = path.parent() else {
        return Err(format!("cannot remove root directory {}", path.display()));
    };
    remove_tree_nofollow(
        parent,
        path,
        SAFE_CLEANUP_PREFIX,
        &SAFE_CLEANUP_COUNTER,
        None,
    )
}

pub(crate) fn read_urandom_hex(byte_len: usize) -> String {
    let mut bytes = vec![0_u8; byte_len];
    let mut urandom = File::open(DEV_URANDOM)
        .unwrap_or_else(|error| panic!("cannot open {DEV_URANDOM}: {error}"));
    urandom
        .read_exact(&mut bytes)
        .unwrap_or_else(|error| panic!("cannot read {DEV_URANDOM}: {error}"));
    let mut hex = String::with_capacity(byte_len * 2);
    for byte in bytes {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn is_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

pub(crate) fn is_executable_regular_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| {
        metadata.is_file() && metadata.permissions().mode() & ANY_EXECUTE_BITS != 0
    })
}

pub(crate) fn is_non_dir_entry_nofollow(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.file_type().is_dir())
}

pub(crate) fn agent_tmp_directory(run: &Path, agent: u32) -> PathBuf {
    run.join(AGENT_TMP_DIRECTORY_NAME).join(agent.to_string())
}

pub(crate) fn prepare_agent_tmp_directory(run: &Path, agent: u32) -> Result<(), String> {
    let root = run.join(AGENT_TMP_DIRECTORY_NAME);
    match std::fs::symlink_metadata(&root) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Err(format!("{} is not a directory", root.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            DirBuilder::new()
                .mode(OWNER_RWX_MODE)
                .create(&root)
                .map_err(|error| format!("cannot create {}: {error}", root.display()))?;
        }
        Err(error) => return Err(format!("cannot inspect {}: {error}", root.display())),
    }
    chmod_dir_nofollow(&root)?;
    let _root_dir = open_dir_nofollow(&root)?;
    let slot = agent_tmp_directory(run, agent);
    remove_untrusted_dir(&root, &slot, CleanupMode::Stopped)?;
    DirBuilder::new()
        .mode(OWNER_RWX_MODE)
        .create(&slot)
        .map_err(|error| format!("cannot create {}: {error}", slot.display()))?;
    let _slot_dir = open_dir_nofollow(&slot)?;
    Ok(())
}

pub(crate) fn remove_agent_tmp_directory(run: &Path, agent: u32) -> Result<(), String> {
    let root = run.join(AGENT_TMP_DIRECTORY_NAME);
    match std::fs::symlink_metadata(&root) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Err(format!("{} is not a directory", root.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot inspect {}: {error}", root.display())),
    }
    ensure_owner_rwx_io(&root)
        .map_err(|error| format!("cannot prepare {}: {error}", root.display()))?;
    remove_untrusted_dir(
        &root,
        &agent_tmp_directory(run, agent),
        CleanupMode::Stopped,
    )
}

pub(crate) fn clear_agent_tmp_root(run: &Path) -> Result<(), String> {
    let root = run.join(AGENT_TMP_DIRECTORY_NAME);
    match std::fs::symlink_metadata(&root) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return remove_file_if_exists(&root),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot inspect {}: {error}", root.display())),
    }
    ensure_owner_rwx_io(&root)
        .map_err(|error| format!("cannot prepare {}: {error}", root.display()))?;
    let entries = std::fs::read_dir(&root)
        .map_err(|error| format!("cannot read {}: {error}", root.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read {}: {error}", root.display()))?;
        remove_untrusted_dir(&root, &entry.path(), CleanupMode::Stopped)?;
    }
    match std::fs::remove_dir(&root) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot remove {}: {error}", root.display())),
    }
}

pub(crate) fn sweep_quarantined_children(parent_dir: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(parent_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("cannot inspect {}: {error}", parent_dir.display())),
    }
    ensure_owner_rwx_io(parent_dir)
        .map_err(|error| format!("cannot prepare {}: {error}", parent_dir.display()))?;
    let entries = std::fs::read_dir(parent_dir)
        .map_err(|error| format!("cannot read {}: {error}", parent_dir.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|error| format!("cannot read {}: {error}", parent_dir.display()))?;
        if let Ok(name) = entry.file_name().into_string()
            && is_untrusted_cleanup_name(&name)
        {
            remove_untrusted_dir(parent_dir, &entry.path(), CleanupMode::Stopped)?;
        }
    }
    Ok(true)
}

pub(crate) fn sweep_agent_tmp_quarantines(run: &Path) -> Result<(), String> {
    let _ = sweep_quarantined_children(&run.join(AGENT_TMP_DIRECTORY_NAME))?;
    Ok(())
}

pub(crate) fn canonicalize_account_auth_file(
    auth_file: &Path,
    account: &str,
) -> Result<PathBuf, String> {
    if auth_file.as_os_str().as_encoded_bytes().ends_with(b"/") || auth_file.is_dir() {
        return Err(format!(
            "account {account:?} login path {} is a directory; remove it and sign in again",
            auth_file.display()
        ));
    }
    let (Some(parent), Some(file_name)) = (auth_file.parent(), auth_file.file_name()) else {
        return Err(format!(
            "account {account:?} has no login file at {}",
            auth_file.display()
        ));
    };
    let auth_dir = parent.canonicalize().map_err(|error| {
        format!(
            "cannot resolve login directory for account {account:?} ({}): {error}",
            auth_file.display()
        )
    })?;
    if let Ok(metadata) = std::fs::symlink_metadata(auth_file)
        && metadata.file_type().is_symlink()
    {
        let target = auth_file.canonicalize().map_err(|error| {
            format!(
                "account {account:?} login file {} is a broken symlink ({error}); sign in again",
                auth_file.display()
            )
        })?;
        if !target.starts_with(&auth_dir) {
            return Err(format!(
                "account {account:?} login file {} is a symlink outside its directory {}; replace it with a regular login file",
                auth_file.display(),
                auth_dir.display()
            ));
        }
    }
    Ok(auth_dir.join(file_name))
}

pub(crate) fn account_auth_entry_exists(auth_file: &Path) -> bool {
    std::fs::symlink_metadata(auth_file).is_ok()
}

pub(crate) fn read_confined_account_auth_bytes(auth_path: &Path, limit: u64) -> Option<Vec<u8>> {
    let parent = auth_path.parent()?;
    let _dir_fd = open_dir_nofollow(parent).ok()?;
    let canonical = canonicalize_account_auth_file(auth_path, "account").ok()?;
    let link_meta = std::fs::symlink_metadata(&canonical).ok()?;
    let resolved = if link_meta.file_type().is_symlink() {
        canonical.canonicalize().ok()?
    } else if link_meta.file_type().is_file() {
        canonical
    } else {
        return None;
    };
    read_regular_nofollow(&resolved, limit).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(label: &str) -> Self {
            let path = Path::new("/tmp").join(format!(
                "smenos-fs-safe-{label}-{}-{}",
                std::process::id(),
                read_urandom_hex(6)
            ));
            std::fs::create_dir_all(&path).expect("create temp root");
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = remove_dir_all_safe(&self.0);
        }
    }

    #[test]
    fn chmod_dir_nofollow_repairs_mode_000_without_following_symlinks() {
        let root = TempRoot::new("chmod000");
        let locked = root.0.join("locked");
        std::fs::create_dir(&locked).expect("create locked dir");
        std::fs::set_permissions(&locked, Permissions::from_mode(0o000)).expect("chmod 000");
        assert_eq!(
            std::fs::symlink_metadata(&locked)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777,
            0o000
        );

        chmod_dir_nofollow(&locked).expect("repair 000 directory");
        assert_eq!(
            std::fs::symlink_metadata(&locked)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        let target = root.0.join("victim");
        std::fs::create_dir(&target).expect("create victim");
        std::fs::set_permissions(&target, Permissions::from_mode(0o755)).expect("chmod 755");
        let link = root.0.join("dir-link");
        symlink(&target, &link).expect("create dir symlink");
        assert!(chmod_dir_nofollow(&link).is_err());
        assert_eq!(
            std::fs::symlink_metadata(&target)
                .expect("victim meta")
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        let reg = root.0.join("plain.txt");
        std::fs::write(&reg, b"data").expect("write file");
        let err = ensure_owner_rwx_io(&reg).expect_err("non-dir rejected without panic");
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        let link_err = ensure_owner_rwx_io(&link).expect_err("symlink rejected without panic");
        assert_eq!(link_err.kind(), ErrorKind::InvalidInput);
    }

    #[test]
    fn remove_untrusted_dir_deletes_nested_000_trees_and_preserves_symlink_targets() {
        let root = TempRoot::new("rmtree");
        let victim = root.0.join("outside-victim");
        std::fs::create_dir(&victim).expect("create outside victim");
        std::fs::write(victim.join("keep.txt"), b"keep").expect("write keep");
        std::fs::set_permissions(&victim, Permissions::from_mode(0o555)).expect("chmod 555");

        let work = root.0.join("work");
        std::fs::create_dir(&work).expect("create work");
        let untrusted = work.join("slot");
        let deep = untrusted.join("a/b/c");
        std::fs::create_dir_all(&deep).expect("create deep tree");
        std::fs::write(deep.join("payload"), b"x").expect("write payload");
        symlink(&victim, untrusted.join("a/escape")).expect("create escape symlink");
        std::fs::set_permissions(&deep, Permissions::from_mode(0o000)).expect("chmod c 000");
        std::fs::set_permissions(untrusted.join("a/b"), Permissions::from_mode(0o000))
            .expect("chmod b 000");
        std::fs::set_permissions(untrusted.join("a"), Permissions::from_mode(0o000))
            .expect("chmod a 000");
        std::fs::set_permissions(&untrusted, Permissions::from_mode(0o000))
            .expect("chmod slot 000");

        remove_untrusted_dir(&work, &untrusted, CleanupMode::Stopped)
            .expect("remove untrusted 000 tree");
        assert!(!untrusted.exists());
        assert!(victim.join("keep.txt").is_file());
        assert_eq!(
            std::fs::symlink_metadata(&victim)
                .expect("victim meta")
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        std::fs::set_permissions(&victim, Permissions::from_mode(0o700)).expect("restore victim");
    }
}
