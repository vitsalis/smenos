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
use std::collections::HashSet;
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
const STREAM_JOURNAL_LINE_BYTES_MAX: usize = 4 * 1024 * 1024;
const METADATA_FILE_BYTES_MAX: u64 = 16 * 1024 * 1024;

#[cfg(any(
    target_arch = "aarch64",
    target_arch = "arm",
    target_arch = "powerpc",
    target_arch = "powerpc64"
))]
const ARCH_O_DIR_NOFOLLOW: (i32, i32) = (0o40_000, 0o100_000);
#[cfg(target_arch = "x86_64")]
const ARCH_O_DIR_NOFOLLOW: (i32, i32) = (0o200_000, 0o400_000);
const O_DIRECTORY: i32 = ARCH_O_DIR_NOFOLLOW.0;
const O_NOFOLLOW: i32 = ARCH_O_DIR_NOFOLLOW.1;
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
    value
        .chars()
        .any(|ch| ch.is_control() || ch == '\u{2028}' || ch == '\u{2029}')
}

pub(crate) fn validate_filename(name: &str) -> Result<(), String> {
    if name.is_empty() || has_control_char(name) {
        return Err(format!(
            "file name {name:?} is empty or contains control characters"
        ));
    }
    let mut components = Path::new(name).components();
    if name.contains('/')
        || !matches!(
            (components.next(), components.next()),
            (Some(Component::Normal(_)), None)
        )
    {
        return Err(format!(
            "file name {name:?} must be a single file name without directory separators"
        ));
    }
    Ok(())
}

fn open_dir_path_nofollow_io(path: &Path) -> std::io::Result<(File, u32)> {
    let not_dir = || {
        std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("{} is not a directory", path.display()),
        )
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_PATH | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(ELOOP) || err.kind() == ErrorKind::NotADirectory {
                not_dir()
            } else {
                err
            }
        })?;
    let meta = file.metadata()?;
    if !meta.file_type().is_dir() {
        return Err(not_dir());
    }
    Ok((file, meta.permissions().mode() & PERMISSION_MASK))
}

pub(crate) fn ensure_owner_rwx_io(path: &Path) -> std::io::Result<()> {
    let (file, mode) = open_dir_path_nofollow_io(path)?;
    if mode & OWNER_RWX_MODE != OWNER_RWX_MODE {
        std::fs::set_permissions(
            proc_fd_path(&file),
            Permissions::from_mode(mode | OWNER_RWX_MODE),
        )?;
    }
    Ok(())
}

fn chmod_dir_mode(path: &Path, target_mode: u32, exact: bool) -> Result<(), String> {
    let (file, mode) = open_dir_path_nofollow_io(path).map_err(|error| {
        if exact && error.kind() == ErrorKind::InvalidInput {
            error.to_string()
        } else {
            format!("cannot open {}: {error}", path.display())
        }
    })?;
    if (exact && mode != target_mode) || (!exact && mode & target_mode != target_mode) {
        std::fs::set_permissions(proc_fd_path(&file), Permissions::from_mode(target_mode))
            .map_err(|error| format!("cannot set permissions on {}: {error}", path.display()))?;
    }
    Ok(())
}

pub(crate) fn chmod_dir_nofollow(path: &Path) -> Result<(), String> {
    chmod_dir_mode(path, OWNER_RWX_MODE, false)
}

pub(crate) fn chmod_dir_exact_nofollow(path: &Path, target_mode: u32) -> Result<(), String> {
    chmod_dir_mode(path, target_mode, true)
}

fn open_dir_nofollow_at(
    open_path: &Path,
    display_path: &Path,
    eloop_not_dir: bool,
) -> Result<Option<File>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(open_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error)
            if eloop_not_dir
                && (error.raw_os_error() == Some(ELOOP)
                    || error.kind() == ErrorKind::NotADirectory) =>
        {
            return Err(format!("{} is not a directory", display_path.display()));
        }
        Err(error) => return Err(format!("cannot open {}: {error}", display_path.display())),
    };
    if !file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", display_path.display()))?
        .file_type()
        .is_dir()
    {
        return Err(format!("{} is not a directory", display_path.display()));
    }
    Ok(Some(file))
}

pub(crate) fn open_dir_in_dir_nofollow_opt(
    dir: &File,
    display_dir: &Path,
    name: &str,
) -> Result<Option<File>, String> {
    validate_filename(name)?;
    open_dir_nofollow_at(
        &proc_fd_child_path(dir, name),
        &display_dir.join(name),
        true,
    )
}

fn not_found_err(prefix: &str, label: &str) -> String {
    format!(
        "{prefix} {label}: {}",
        std::io::Error::from(ErrorKind::NotFound)
    )
}

pub(crate) fn open_dir_nofollow(path: &Path) -> Result<File, String> {
    open_dir_nofollow_at(path, path, false)?
        .ok_or_else(|| not_found_err("cannot open", &path.display().to_string()))
}

fn create_owned_dir_nofollow(path: &Path, recursive: bool) -> Result<(), String> {
    DirBuilder::new()
        .recursive(recursive)
        .mode(OWNER_RWX_MODE)
        .create(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    let _dir = open_dir_nofollow(path)?;
    Ok(())
}

fn prepare_owned_root_dir(root: &Path, recursive: bool) -> Result<(), String> {
    match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Err(format!("{} is not a directory", root.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            create_owned_dir_nofollow(root, recursive)?
        }
        Err(error) => return Err(format!("cannot inspect {}: {error}", root.display())),
    }
    chmod_dir_nofollow(root)?;
    let _root_dir = open_dir_nofollow(root)?;
    Ok(())
}

pub(crate) fn ensure_dir_exists(path: &Path) -> Result<(), String> {
    create_owned_dir_nofollow(path, true)
}

pub(crate) fn remove_file_if_exists(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot remove {}: {error}", path.display())),
    }
}

pub(crate) fn remove_proxy_usage_file(run: &Path, agent: u32) -> Result<(), String> {
    remove_file_if_exists(
        &run.join(PROXY_USAGE_DIRECTORY_NAME)
            .join(format!("{agent}.json")),
    )
}

pub(crate) fn read_dir_at(dir: &File, display_dir: &Path) -> Result<ReadDir, String> {
    std::fs::read_dir(proc_fd_path(dir))
        .map_err(|error| format!("cannot read {}: {error}", display_dir.display()))
}

fn open_regular_nofollow_opts(
    opts: &mut OpenOptions,
    open_path: &Path,
    label: &str,
    eloop_detail: &str,
    non_file_detail: &str,
) -> Result<Option<(File, std::fs::Metadata)>, String> {
    let file = match opts
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(open_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(ELOOP) => {
            return Err(format!("{label} {eloop_detail}"));
        }
        Err(error) => return Err(format!("cannot open {label}: {error}")),
    };
    let meta = file
        .metadata()
        .map_err(|error| format!("cannot inspect {label}: {error}"))?;
    if !meta.file_type().is_file() {
        return Err(format!("{label} {non_file_detail}"));
    }
    Ok(Some((file, meta)))
}

fn open_regular_nofollow_opt(
    path: &Path,
    symlink_detail: &str,
) -> Result<Option<(File, u64)>, String> {
    Ok(open_regular_nofollow_opts(
        OpenOptions::new().read(true),
        path,
        &path.display().to_string(),
        symlink_detail,
        "is not a regular file",
    )?
    .map(|(f, m)| (f, m.len())))
}

fn open_regular_path(path: &Path, nofollow: bool) -> Result<(File, u64), String> {
    let flags = O_NONBLOCK | O_CLOEXEC | if nofollow { O_NOFOLLOW } else { 0 };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|error| {
            if nofollow && error.raw_os_error() == Some(ELOOP) {
                format!("{} is a symlink, not a regular file", path.display())
            } else {
                format!("cannot read {}: {error}", path.display())
            }
        })?;
    let meta = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok((file, meta.len()))
}

pub(crate) fn open_regular_nofollow(path: &Path) -> Result<File, String> {
    open_regular_path(path, true).map(|(file, _)| file)
}

fn read_file_bounded(file: File, len: u64, limit: u64, label: &str) -> Result<Vec<u8>, String> {
    if len > limit {
        return Err(format!(
            "{label} exceeds the {limit}-byte limit ({len} bytes)"
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {label}: {error}"))?;
    if bytes.len() as u64 > limit {
        return Err(format!("{label} exceeds the {limit}-byte limit"));
    }
    Ok(bytes)
}

fn open_regular_in_parent_nofollow(
    path: &Path,
    suffix: &str,
) -> Result<Option<(File, u64)>, String> {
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
    let Some(dir) = open_dir_nofollow_at(parent, parent, true)? else {
        return Ok(None);
    };
    Ok(open_regular_nofollow_opts(
        OpenOptions::new().read(true),
        &proc_fd_child_path(&dir, name),
        &path.display().to_string(),
        &format!("is a symlink, not a regular file; {suffix}"),
        &format!("is not a regular file; {suffix}"),
    )?
    .map(|(f, m)| (f, m.len())))
}

pub(crate) fn open_agent_journal_nofollow(path: &Path) -> Result<Option<(File, u64)>, String> {
    open_regular_in_parent_nofollow(path, "replace the agent session with `smenos replace`")
}

pub(crate) fn agent_journal_len_nofollow(path: &Path) -> Result<u64, String> {
    Ok(open_agent_journal_nofollow(path)?.map_or(0, |(_, len)| len))
}

pub(crate) fn read_optional_regular_nofollow(
    path: &Path,
    limit: u64,
) -> Result<Option<Vec<u8>>, String> {
    let Some((file, len)) = open_regular_in_parent_nofollow(path, "remove or replace it")? else {
        return Ok(None);
    };
    read_file_bounded(file, len, limit, &path.display().to_string()).map(Some)
}

pub(crate) fn read_regular_nofollow(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let (file, len) = open_regular_path(path, true)?;
    read_file_bounded(file, len, limit, &path.display().to_string())
}

pub(crate) fn read_regular_nofollow_optional(
    path: &Path,
    limit: u64,
) -> Result<Option<Vec<u8>>, String> {
    let Some((file, len)) = open_regular_nofollow_opt(path, "is not a regular file")? else {
        return Ok(None);
    };
    read_file_bounded(file, len, limit, &path.display().to_string()).map(Some)
}

pub(crate) fn read_regular_capped(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let (file, len) = open_regular_path(path, false)?;
    read_file_bounded(file, len, limit, &path.display().to_string())
}

pub(crate) fn visit_regular_lines_streaming(
    path: &Path,
    mut on_line: impl FnMut(usize, &str) -> Result<(), String>,
) -> Result<(u64, bool), String> {
    let (file, _) = open_regular_path(path, false)?;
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
                if line_buf.len().saturating_add(chunk.len()) > STREAM_JOURNAL_LINE_BYTES_MAX {
                    return Err(format!(
                        "{} line {line_no} exceeds the {STREAM_JOURNAL_LINE_BYTES_MAX}-byte line limit",
                        path.display()
                    ));
                }
                line_buf.extend_from_slice(chunk);
                chunk.len()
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
    match std::fs::symlink_metadata(proc_fd_child_path(dir, name)) {
        Ok(meta) if meta.file_type().is_dir() => Err(format!(
            "{name} in {} is a directory; session files must not be directories",
            display_dir.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "cannot inspect {name} in {}: {error}",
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
    let label = format!("{name} in {}", display_dir.display());
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(proc_fd_child_path(dir, name))
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(ELOOP) => {
            return Ok(None);
        }
        Err(error) => return Err(format!("cannot open {label}: {error}")),
    };
    let meta = file
        .metadata()
        .map_err(|error| format!("cannot inspect {label}: {error}"))?;
    if !meta.file_type().is_file() || meta.len() > limit {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {label}: {error}"))?;
    Ok((bytes.len() as u64 <= limit).then_some(bytes))
}

pub(crate) fn is_atomic_write_temp_name(name: &str) -> bool {
    name.starts_with(ATOMIC_WRITE_TEMP_PREFIX)
}

fn create_temp_file_nofollow(
    base_dir: &Path,
    display_dir: &Path,
    mode: Option<u32>,
) -> Result<(PathBuf, File), String> {
    let pid = std::process::id();
    loop {
        let seq = WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = base_dir.join(format!("{ATOMIC_WRITE_TEMP_PREFIX}{pid}-{seq}"));
        let mut opts = OpenOptions::new();
        opts.write(true)
            .create_new(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
        if let Some(bits) = mode {
            opts.mode(bits);
        }
        match opts.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "cannot create temporary file in {}: {error}",
                    display_dir.display()
                ));
            }
        }
    }
}

fn commit_temp_writer(
    mut file: File,
    tmp_path: &Path,
    target: &Path,
    write_fn: impl FnOnce(&mut File) -> std::io::Result<()>,
    write_ctx: &str,
    rename_ctx: &str,
) -> Result<(), String> {
    if let Err(error) = write_fn(&mut file).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(tmp_path);
        return Err(format!("{write_ctx}: {error}"));
    }
    drop(file);
    if let Err(error) = std::fs::rename(tmp_path, target) {
        let _ = std::fs::remove_file(tmp_path);
        return Err(format!("{rename_ctx}: {error}"));
    }
    Ok(())
}

pub fn file_write_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (temp, file) = create_temp_file_nofollow(parent, parent, None)?;
    let ctx = format!("cannot write {}", path.display());
    commit_temp_writer(file, &temp, path, |f| f.write_all(contents), &ctx, &ctx)?;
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
    let (tmp_path, file) = create_temp_file_nofollow(&proc_fd_path(dir), display_dir, None)?;
    commit_temp_writer(
        file,
        &tmp_path,
        &proc_fd_child_path(dir, name),
        |f| f.write_all(bytes),
        &format!("cannot write {name} in {}", display_dir.display()),
        &format!("cannot replace {name} in {}", display_dir.display()),
    )?;
    let _ = dir.sync_all();
    Ok(())
}

pub(crate) fn open_regular_in_dir_nofollow(
    dir: &File,
    display_dir: &Path,
    name: &str,
) -> Result<(File, std::fs::Metadata), String> {
    validate_filename(name)?;
    let label = format!("{name} in {}", display_dir.display());
    open_regular_nofollow_opts(
        OpenOptions::new().read(true),
        &proc_fd_child_path(dir, name),
        &label,
        "is not a regular file",
        "is not a regular file",
    )?
    .ok_or_else(|| not_found_err("cannot open", &label))
}

pub(crate) fn open_append_regular_in_dir_nofollow(
    dir: &File,
    display_dir: &Path,
    name: &str,
) -> Result<File, String> {
    validate_filename(name)?;
    let label = format!("{name} in {}", display_dir.display());
    open_regular_nofollow_opts(
        OpenOptions::new().create(true).append(true),
        &proc_fd_child_path(dir, name),
        &label,
        "is a symlink",
        "is not a regular file",
    )?
    .map(|(file, _)| file)
    .ok_or_else(|| not_found_err("cannot open", &label))
}

fn open_staged_regular_with_len(
    dir: &File,
    display_dir: &Path,
    name: &str,
) -> Result<(File, u64), String> {
    let (file, meta) = open_regular_in_dir_nofollow(dir, display_dir, name)?;
    if meta.nlink() != 1 {
        return Err(format!(
            "{name} in {} is not a single-link regular file",
            display_dir.display()
        ));
    }
    Ok((file, meta.len()))
}

pub(crate) fn open_staged_regular_at(
    dir: &File,
    display_dir: &Path,
    name: &str,
) -> Result<File, String> {
    open_staged_regular_with_len(dir, display_dir, name).map(|(f, _)| f)
}

pub(crate) fn read_staged_regular_at(
    dir: &File,
    display_dir: &Path,
    name: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let (file, len) = open_staged_regular_with_len(dir, display_dir, name)?;
    read_file_bounded(
        file,
        len,
        max_bytes as u64,
        &format!("{name} in {}", display_dir.display()),
    )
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
        let dir_fd = match chmod_dir_nofollow(&dir).and_then(|()| open_dir_nofollow(&dir)) {
            Ok(fd) => fd,
            Err(err) => match std::fs::symlink_metadata(&dir) {
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Ok(changed) if !changed.file_type().is_dir() => {
                    remove_file_if_exists(&dir)?;
                    continue;
                }
                _ if retries < CLEANUP_RETRIES => {
                    stack.push((dir, retries + 1));
                    continue;
                }
                _ => return Err(err),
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
    let mut urandom =
        File::open(DEV_URANDOM).unwrap_or_else(|err| panic!("cannot open {DEV_URANDOM}: {err}"));
    urandom
        .read_exact(&mut bytes)
        .unwrap_or_else(|err| panic!("cannot read {DEV_URANDOM}: {err}"));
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
    prepare_owned_root_dir(&root, false)?;
    let slot = agent_tmp_directory(run, agent);
    remove_untrusted_dir(&root, &slot, CleanupMode::Stopped)?;
    create_owned_dir_nofollow(&slot, false)
}

pub(crate) fn remove_agent_tmp_directory(run: &Path, agent: u32) -> Result<(), String> {
    let root = run.join(AGENT_TMP_DIRECTORY_NAME);
    if !is_real_dir_nofollow(&root)? {
        return Ok(());
    }
    ensure_owner_rwx_io(&root)
        .map_err(|error| format!("cannot prepare {}: {error}", root.display()))?;
    remove_untrusted_dir(
        &root,
        &agent_tmp_directory(run, agent),
        CleanupMode::Stopped,
    )
}

fn sweep_dir_entries(
    parent_dir: &Path,
    remove_non_dir_root: bool,
    keep_filter: impl Fn(&std::ffi::OsStr) -> bool,
) -> Result<bool, String> {
    match std::fs::symlink_metadata(parent_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) if remove_non_dir_root => {
            remove_file_if_exists(parent_dir)?;
            return Ok(false);
        }
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("cannot inspect {}: {error}", parent_dir.display())),
    }
    ensure_owner_rwx_io(parent_dir)
        .map_err(|error| format!("cannot prepare {}: {error}", parent_dir.display()))?;
    for entry in std::fs::read_dir(parent_dir)
        .map_err(|error| format!("cannot read {}: {error}", parent_dir.display()))?
    {
        let entry =
            entry.map_err(|error| format!("cannot read {}: {error}", parent_dir.display()))?;
        if keep_filter(&entry.file_name()) {
            remove_untrusted_dir(parent_dir, &entry.path(), CleanupMode::Stopped)?;
        }
    }
    Ok(true)
}

pub(crate) fn clear_agent_tmp_root(run: &Path) -> Result<(), String> {
    let root = run.join(AGENT_TMP_DIRECTORY_NAME);
    if !sweep_dir_entries(&root, true, |_| true)? {
        return Ok(());
    }
    match std::fs::remove_dir(&root) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot remove {}: {error}", root.display())),
    }
}

pub(crate) fn sweep_quarantined_children(parent_dir: &Path) -> Result<bool, String> {
    sweep_dir_entries(parent_dir, false, |name| {
        name.to_str().is_some_and(is_untrusted_cleanup_name)
    })
}

pub(crate) fn sweep_agent_tmp_quarantines(run: &Path) -> Result<(), String> {
    let _ = sweep_quarantined_children(&run.join(AGENT_TMP_DIRECTORY_NAME))?;
    Ok(())
}

fn open_confined_account_auth_file(
    auth_file: &Path,
    account: &str,
) -> Result<(File, u64, PathBuf), String> {
    let disp = auth_file.display();
    let dir_err = || {
        format!("account {account:?} login path {disp} is a directory; remove it and sign in again")
    };
    if auth_file.as_os_str().as_encoded_bytes().ends_with(b"/") {
        return Err(dir_err());
    }
    let (Some(parent), Some(name)) = (
        auth_file.parent(),
        auth_file.file_name().and_then(|n| n.to_str()),
    ) else {
        return Err(format!("account {account:?} has no login file at {disp}"));
    };
    validate_filename(name)?;
    let dir_fd = open_dir_nofollow_at(parent, parent, true)?.ok_or_else(|| {
        not_found_err(
            &format!("cannot resolve login directory for account {account:?}"),
            &disp.to_string(),
        )
    })?;
    let auth_dir = std::fs::canonicalize(proc_fd_path(&dir_fd)).map_err(|e| {
        format!("cannot resolve login directory for account {account:?} ({disp}): {e}")
    })?;
    let child_fd = proc_fd_child_path(&dir_fd, name);
    let child_meta = std::fs::symlink_metadata(&child_fd)
        .map_err(|e| format!("cannot inspect login file for account {account:?} ({disp}): {e}"))?;
    let (target_dir, display_dir, target_name, canonical) = if child_meta.file_type().is_symlink() {
        let target = std::fs::canonicalize(&child_fd).map_err(|e| {
            format!(
                "account {account:?} login file {disp} is a broken symlink ({e}); sign in again"
            )
        })?;
        let Ok(rel) = target.strip_prefix(&auth_dir) else {
            return Err(format!(
                "account {account:?} login file {disp} is a symlink outside its directory {}; replace it with a regular login file",
                auth_dir.display()
            ));
        };
        let normal_str = |c| match c {
            Component::Normal(p) => p.to_str(),
            _ => None,
        };
        let mut comps = rel.components();
        let last = comps
            .next_back()
            .and_then(normal_str)
            .ok_or_else(&dir_err)?;
        let (mut fd, mut cur) = (dir_fd, auth_dir);
        for comp in comps {
            let part = normal_str(comp).ok_or_else(&dir_err)?;
            fd = open_dir_in_dir_nofollow_opt(&fd, &cur, part)?.ok_or_else(|| {
                not_found_err("cannot open", &cur.join(part).display().to_string())
            })?;
            cur.push(part);
        }
        (fd, cur, last.to_owned(), target)
    } else {
        let canonical = auth_dir.join(name);
        (dir_fd, auth_dir, name.to_owned(), canonical)
    };
    if std::fs::symlink_metadata(proc_fd_child_path(&target_dir, &target_name))
        .is_ok_and(|m| m.file_type().is_dir())
    {
        return Err(dir_err());
    }
    let (file, meta) = open_regular_in_dir_nofollow(&target_dir, &display_dir, &target_name)?;
    Ok((file, meta.len(), canonical))
}

pub(crate) fn canonicalize_account_auth_file(
    auth_file: &Path,
    account: &str,
) -> Result<PathBuf, String> {
    open_confined_account_auth_file(auth_file, account).map(|(_, _, path)| path)
}

pub(crate) fn path_exists_nofollow(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

pub(crate) fn read_confined_account_auth_bytes(auth_path: &Path, limit: u64) -> Option<Vec<u8>> {
    let (file, len, _) = open_confined_account_auth_file(auth_path, "account").ok()?;
    read_file_bounded(file, len, limit, &auth_path.display().to_string()).ok()
}

pub(crate) fn symlink_metadata_nofollow(path: &Path) -> std::io::Result<std::fs::Metadata> {
    std::fs::symlink_metadata(path)
}

pub(crate) fn canonicalize_dir_or_file(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

pub(crate) fn read_link_nofollow(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::read_link(path)
}

pub(crate) fn proc_self_uid() -> Option<u32> {
    std::fs::metadata("/proc/self").ok().map(|meta| meta.uid())
}

pub(crate) fn create_dir_all_regular(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))
}

pub(crate) fn copy_regular_file(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::copy(src, dst).map(|_| ()).map_err(|error| {
        format!(
            "cannot copy {} to {}: {error}",
            src.display(),
            dst.display()
        )
    })
}

pub(crate) fn file_read_regular_nofollow(path: &Path) -> Result<Vec<u8>, String> {
    read_regular_nofollow(path, METADATA_FILE_BYTES_MAX)
}

pub(crate) fn text_read_regular_nofollow(path: &Path) -> Result<String, String> {
    String::from_utf8(file_read_regular_nofollow(path)?)
        .map_err(|_| format!("{} is not UTF-8 text", path.display()))
}

pub(crate) fn read_optional_utf8_regular_nofollow(path: &Path) -> Result<Option<String>, String> {
    let Some((file, len)) = open_regular_nofollow_opt(path, "is a symlink, not a regular file")?
    else {
        return Ok(None);
    };
    let bytes = read_file_bounded(
        file,
        len,
        METADATA_FILE_BYTES_MAX,
        &path.display().to_string(),
    )?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| format!("{} is not UTF-8 text", path.display()))
}

pub(crate) fn is_real_dir_nofollow(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("{} is a symlink, not a directory", path.display()))
        }
        Ok(meta) if meta.file_type().is_dir() => Ok(true),
        Ok(_) => Err(format!("{} is not a directory", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

pub(crate) fn chmod_executable_nofollow(path: &Path) -> Result<(), String> {
    let file = open_regular_nofollow(path)?;
    std::fs::set_permissions(proc_fd_path(&file), Permissions::from_mode(0o755))
        .map_err(|error| format!("cannot chmod {}: {error}", path.display()))
}

pub(crate) fn sorted_dir_children_safe(directory: &Path) -> Result<Vec<PathBuf>, String> {
    let dir_fd = open_dir_nofollow(directory)?;
    let mut children = Vec::new();
    for entry in read_dir_at(&dir_fd, directory)? {
        let entry =
            entry.map_err(|error| format!("cannot read {}: {error}", directory.display()))?;
        children.push(directory.join(entry.file_name()));
    }
    children.sort();
    Ok(children)
}

fn sorted_dir_entry_names(dir_fd: &File, display_dir: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in read_dir_at(dir_fd, display_dir)? {
        let entry =
            entry.map_err(|error| format!("cannot read {}: {error}", display_dir.display()))?;
        let Ok(name) = entry.file_name().into_string() else {
            return Err(format!(
                "{} holds an entry whose name is not UTF-8",
                display_dir.display()
            ));
        };
        validate_filename(&name)?;
        names.push(name);
    }
    names.sort();
    Ok(names)
}

fn copy_regular_into_dir(
    src_fd: &File,
    cur_src: &Path,
    dst_fd: &File,
    cur_dst: &Path,
    name: &str,
) -> Result<(), String> {
    let src_display = cur_src.join(name);
    let dst_child_fd = proc_fd_child_path(dst_fd, name);
    let dst_display = cur_dst.join(name);
    match std::fs::symlink_metadata(&dst_child_fd) {
        Ok(existing) if existing.file_type().is_file() => {}
        Ok(_) => return Err(format!("{} is not a regular file", dst_display.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect {}: {error}", dst_display.display())),
    }
    let (mut src_file, src_meta) = open_regular_in_dir_nofollow(src_fd, cur_src, name)?;
    let mode = if src_meta.permissions().mode() & ANY_EXECUTE_BITS != 0 {
        0o755
    } else {
        0o644
    };
    let (tmp_path, tmp_file) =
        create_temp_file_nofollow(&proc_fd_path(dst_fd), cur_dst, Some(mode))?;
    let write_ctx = format!(
        "cannot copy {} to {}",
        src_display.display(),
        dst_display.display()
    );
    let rename_ctx = format!("cannot replace {}", dst_display.display());
    commit_temp_writer(
        tmp_file,
        &tmp_path,
        &dst_child_fd,
        |out| {
            std::io::copy(&mut src_file, out).and_then(|_| {
                std::fs::set_permissions(proc_fd_path(out), Permissions::from_mode(mode))
            })
        },
        &write_ctx,
        &rename_ctx,
    )
}

pub fn copy_workspace_tree_nofollow(src: &Path, dst: &Path) -> Result<(), String> {
    let _src_root = open_dir_nofollow(src)?;
    ensure_dir_exists(dst)?;
    let mut stack: Vec<(PathBuf, PathBuf)> = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((cur_src, cur_dst)) = stack.pop() {
        let src_fd = open_dir_nofollow(&cur_src)?;
        let dst_fd = open_dir_nofollow(&cur_dst)?;
        for name in sorted_dir_entry_names(&src_fd, &cur_src)? {
            let src_display = cur_src.join(&name);
            let dst_child_fd = proc_fd_child_path(&dst_fd, &name);
            let dst_display = cur_dst.join(&name);
            let meta = std::fs::symlink_metadata(proc_fd_child_path(&src_fd, &name))
                .map_err(|error| format!("cannot inspect {}: {error}", src_display.display()))?;
            let kind = meta.file_type();
            if kind.is_symlink() {
                return Err(format!(
                    "{} is a symlink; workspace trees may contain only regular files and directories",
                    src_display.display()
                ));
            }
            if kind.is_dir() {
                match std::fs::symlink_metadata(&dst_child_fd) {
                    Ok(existing) if existing.file_type().is_dir() => {}
                    Ok(_) => return Err(format!("{} is not a directory", dst_display.display())),
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        let created = DirBuilder::new().mode(0o755).create(&dst_child_fd);
                        created
                            .map_err(|e| format!("cannot create {}: {e}", dst_display.display()))?;
                    }
                    Err(e) => return Err(format!("cannot inspect {}: {e}", dst_display.display())),
                }
                let _ = open_dir_nofollow(&dst_display)?;
                stack.push((src_display, dst_display));
            } else if kind.is_file() {
                copy_regular_into_dir(&src_fd, &cur_src, &dst_fd, &cur_dst, &name)?;
            } else {
                return Err(format!(
                    "{} is not a regular file or directory",
                    src_display.display()
                ));
            }
        }
        let _ = dst_fd.sync_all();
    }
    Ok(())
}

pub fn prepare_agent_overlay_workdir(overlay_root: &Path, agent: u32) -> Result<PathBuf, String> {
    prepare_owned_root_dir(overlay_root, true)?;
    let slot = overlay_root.join(agent.to_string());
    remove_untrusted_dir(overlay_root, &slot, CleanupMode::Stopped)?;
    let work = slot.join("work");
    create_owned_dir_nofollow(&slot, false)?;
    create_owned_dir_nofollow(&work, false)?;
    Ok(work)
}

pub fn collect_tree_inodes(dir: &Path) -> Result<HashSet<(u64, u64)>, String> {
    let mut inodes = HashSet::new();
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_symlink() => return Ok(inodes),
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(meta) => {
            inodes.insert((meta.dev(), meta.ino()));
            return Ok(inodes);
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(inodes),
        Err(error) => return Err(format!("cannot inspect {}: {error}", dir.display())),
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let dir_fd = open_dir_nofollow(&cur)?;
        let fd_base = proc_fd_path(&dir_fd);
        for entry in read_dir_at(&dir_fd, &cur)? {
            let name = entry
                .map_err(|error| format!("cannot read {}: {error}", cur.display()))?
                .file_name();
            let meta = std::fs::symlink_metadata(fd_base.join(&name)).map_err(|error| {
                format!("cannot inspect {}: {error}", cur.join(&name).display())
            })?;
            if meta.file_type().is_dir() {
                stack.push(cur.join(&name));
            } else if !meta.file_type().is_symlink() {
                inodes.insert((meta.dev(), meta.ino()));
            }
        }
    }
    Ok(inodes)
}

fn scan_tree_impl(
    dir: &Path,
    forbidden_inodes: &HashSet<(u64, u64)>,
    allow_internal_symlinks: bool,
) -> Result<(), String> {
    if !is_real_dir_nofollow(dir)? {
        return Err(not_found_err("cannot inspect", &dir.display().to_string()));
    }
    let canonical_root = dir
        .canonicalize()
        .map_err(|error| format!("cannot resolve {}: {error}", dir.display()))?;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let dir_fd = open_dir_nofollow(&cur)?;
        for name in sorted_dir_entry_names(&dir_fd, &cur)? {
            let child_display = cur.join(&name);
            let meta = std::fs::symlink_metadata(proc_fd_child_path(&dir_fd, &name))
                .map_err(|error| format!("cannot inspect {}: {error}", child_display.display()))?;
            let kind = meta.file_type();
            if kind.is_dir() {
                stack.push(child_display);
            } else if kind.is_symlink() {
                if !allow_internal_symlinks {
                    return Err(format!(
                        "{} is a symlink; {} must contain only regular files and directories",
                        child_display.display(),
                        dir.display()
                    ));
                }
                let resolved = std::fs::canonicalize(&child_display).map_err(|error| {
                    format!(
                        "{} is a broken symlink ({error}); place files directly inside {} or remove the broken symlink",
                        child_display.display(),
                        dir.display()
                    )
                })?;
                if !resolved.starts_with(&canonical_root) {
                    return Err(format!(
                        "{} is a symlink outside {} (resolves to {}); place files directly inside {}",
                        child_display.display(),
                        dir.display(),
                        resolved.display(),
                        dir.display()
                    ));
                }
            } else if !allow_internal_symlinks && !kind.is_file() {
                return Err(format!(
                    "{} is not a regular file or directory",
                    child_display.display()
                ));
            } else if forbidden_inodes.contains(&(meta.dev(), meta.ino())) {
                return Err(format!(
                    "{} is hardlinked to a protected judge, referee, manifest, or .git file, which would expose it inside the \"bwrap\" agent sandbox; remove {} if the target holds private package data, or replace the hardlink with an independent public file containing no secrets",
                    child_display.display(),
                    child_display.display()
                ));
            }
        }
    }
    Ok(())
}

pub fn scan_tree_no_escaping_symlinks_or_forbidden_inodes(
    dir: &Path,
    forbidden_inodes: &HashSet<(u64, u64)>,
) -> Result<(), String> {
    scan_tree_impl(dir, forbidden_inodes, true)
}

pub(crate) fn scan_tree_regular_only_no_forbidden_inodes(
    dir: &Path,
    forbidden_inodes: &HashSet<(u64, u64)>,
) -> Result<(), String> {
    scan_tree_impl(dir, forbidden_inodes, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn must<T, E: std::fmt::Display>(result: Result<T, E>, context: &str) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{context}: {error}"),
        }
    }

    fn mode_bits(path: &Path) -> u32 {
        must(std::fs::symlink_metadata(path), "meta")
            .permissions()
            .mode()
            & 0o777
    }

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(label: &str) -> Self {
            let path = Path::new("/tmp").join(format!(
                "smenos-fs-safe-{label}-{}-{}",
                std::process::id(),
                read_urandom_hex(6)
            ));
            must(std::fs::create_dir_all(&path), "create temp root");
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
        must(std::fs::create_dir(&locked), "create locked dir");
        must(
            std::fs::set_permissions(&locked, Permissions::from_mode(0o000)),
            "chmod 000",
        );
        assert_eq!(mode_bits(&locked), 0o000);

        must(chmod_dir_nofollow(&locked), "repair 000 directory");
        assert_eq!(mode_bits(&locked), 0o700);

        let target = root.0.join("victim");
        must(std::fs::create_dir(&target), "create victim");
        must(
            std::fs::set_permissions(&target, Permissions::from_mode(0o755)),
            "chmod 755",
        );
        let link = root.0.join("dir-link");
        must(symlink(&target, &link), "create dir symlink");
        assert!(chmod_dir_nofollow(&link).is_err());
        assert_eq!(mode_bits(&target), 0o755);

        let reg = root.0.join("plain.txt");
        must(std::fs::write(&reg, b"data"), "write file");
        assert!(matches!(ensure_owner_rwx_io(&reg), Err(e) if e.kind() == ErrorKind::InvalidInput));
        assert!(
            matches!(ensure_owner_rwx_io(&link), Err(e) if e.kind() == ErrorKind::InvalidInput)
        );
    }
}
