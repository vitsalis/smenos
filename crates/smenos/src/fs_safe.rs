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
const ANY_EXECUTE_BITS: u32 = 0o111;
const AGENT_TMP_DIRECTORY_NAME: &str = "agent-tmp";
const DEV_URANDOM: &str = "/dev/urandom";
const UNTRUSTED_CLEANUP_PREFIX: &str = "cleanup-";
const SAFE_CLEANUP_PREFIX: &str = ".cleanup-";
const ATOMIC_WRITE_TEMP_PREFIX: &str = ".smenos-tmp-";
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

pub(crate) fn next_untrusted_cleanup_path(work_dir: &Path) -> PathBuf {
    let seq = UNTRUSTED_CLEANUP_COUNTER.fetch_add(1, Ordering::Relaxed);
    work_dir.join(format!(
        "{UNTRUSTED_CLEANUP_PREFIX}{}-{seq}",
        std::process::id()
    ))
}

pub(crate) fn is_untrusted_cleanup_name(name: &str) -> bool {
    name.starts_with(UNTRUSTED_CLEANUP_PREFIX)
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

pub(crate) fn ensure_owner_rwx_io(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    assert!(
        meta.file_type().is_dir(),
        "ensure_owner_rwx only operates on a verified directory"
    );
    let mode = meta.permissions().mode();
    if mode & OWNER_RWX_MODE != OWNER_RWX_MODE {
        std::fs::set_permissions(path, Permissions::from_mode(mode | OWNER_RWX_MODE))?;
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

pub(crate) fn chmod_dir_nofollow(path: &Path) -> Result<(), String> {
    let file = open_dir_nofollow(path)?;
    let meta = file
        .metadata()
        .map_err(|error| format!("cannot inspect {}: {error}", path.display()))?;
    if meta.permissions().mode() & OWNER_RWX_MODE != OWNER_RWX_MODE {
        file.set_permissions(Permissions::from_mode(OWNER_RWX_MODE))
            .map_err(|error| format!("cannot chmod {}: {error}", path.display()))?;
    }
    Ok(())
}

pub(crate) fn read_dir_at(dir: &File, display_dir: &Path) -> Result<ReadDir, String> {
    std::fs::read_dir(format!("/proc/self/fd/{}", dir.as_raw_fd()))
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

pub(crate) fn write_atomic_in_dir_nofollow(
    dir: &File,
    display_dir: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<(), String> {
    validate_filename(name)?;
    let seq = WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("{ATOMIC_WRITE_TEMP_PREFIX}{}-{seq}", std::process::id());
    let tmp_path = proc_fd_child_path(dir, &tmp_name);
    let target_path = proc_fd_child_path(dir, name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        .open(&tmp_path)
        .map_err(|error| {
            format!(
                "cannot create temporary file in {}: {error}",
                display_dir.display()
            )
        })?;
    if let Err(error) = file.write_all(bytes) {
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
) -> Result<Vec<u8>, String> {
    let mut file = open_staged_regular_at(dir, display_dir, name)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {name} in {}: {error}", display_dir.display()))?;
    Ok(bytes)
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
    let (allow_direct_chmod, deadline) = match mode {
        CleanupMode::Live { deadline } => (false, Some(deadline)),
        CleanupMode::Stopped => (true, None),
    };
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
            match std::fs::remove_file(&dir) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(format!("cannot remove {}: {error}", dir.display())),
            }
            continue;
        }
        std::fs::set_permissions(&dir, Permissions::from_mode(OWNER_RWX_MODE))
            .map_err(|error| format!("cannot chmod {}: {error}", dir.display()))?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error)
                if error.kind() == ErrorKind::PermissionDenied && retries < CLEANUP_RETRIES =>
            {
                stack.push((dir, retries + 1));
                continue;
            }
            Err(error) => return Err(format!("cannot read {}: {error}", dir.display())),
        };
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
            let child = entry.path();
            let is_dir = match std::fs::symlink_metadata(&child) {
                Ok(child_meta) => child_meta.file_type().is_dir(),
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("cannot inspect {}: {error}", child.display())),
            };
            let needs_quarantine = if is_dir {
                true
            } else {
                match std::fs::remove_file(&child) {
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
                        return Err(format!("cannot remove {}: {error}", child.display()));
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
                let quarantined = next_untrusted_cleanup_path(work_dir);
                let moved = match std::fs::rename(&child, &quarantined) {
                    Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                        let fixed = if chmod_dir_nofollow(&child).is_ok() {
                            true
                        } else if allow_direct_chmod
                            && std::fs::symlink_metadata(&child)
                                .is_ok_and(|child_meta| child_meta.file_type().is_dir())
                        {
                            std::fs::set_permissions(&child, Permissions::from_mode(OWNER_RWX_MODE))
                                .is_ok()
                        } else {
                            false
                        };
                        if fixed {
                            std::fs::rename(&child, &quarantined)
                        } else {
                            match std::fs::remove_dir(&child) {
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
                            child.display(),
                            quarantined.display()
                        ));
                    }
                }
            }
        }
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

fn flatten_remove_dir(staging_parent: &Path, root: &Path) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let meta = match std::fs::symlink_metadata(&dir) {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot inspect {}: {error}", dir.display())),
        };
        if !meta.file_type().is_dir() {
            match std::fs::remove_file(&dir) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(format!("cannot remove {}: {error}", dir.display())),
            }
            continue;
        }
        std::fs::set_permissions(&dir, Permissions::from_mode(OWNER_RWX_MODE))
            .map_err(|error| format!("cannot chmod {}: {error}", dir.display()))?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot read {}: {error}", dir.display())),
        };
        let mut moved_any = false;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("cannot read {}: {error}", dir.display())),
            };
            let child = entry.path();
            let is_dir = match std::fs::symlink_metadata(&child) {
                Ok(child_meta) => child_meta.file_type().is_dir(),
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("cannot inspect {}: {error}", child.display())),
            };
            if !is_dir {
                match std::fs::remove_file(&child) {
                    Ok(()) => continue,
                    Err(error) if error.kind() == ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(format!("cannot remove {}: {error}", child.display()));
                    }
                }
            }
            std::fs::set_permissions(&child, Permissions::from_mode(OWNER_RWX_MODE))
                .map_err(|error| format!("cannot chmod {}: {error}", child.display()))?;
            let seq = SAFE_CLEANUP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let flat =
                staging_parent.join(format!("{SAFE_CLEANUP_PREFIX}{}-{seq}", std::process::id()));
            std::fs::rename(&child, &flat).map_err(|error| {
                format!(
                    "cannot quarantine {} to {}: {error}",
                    child.display(),
                    flat.display()
                )
            })?;
            if !moved_any {
                stack.push(dir.clone());
                moved_any = true;
            }
            stack.push(flat);
        }
        if moved_any {
            continue;
        }
        match std::fs::remove_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot remove {}: {error}", dir.display())),
        }
    }
    Ok(())
}

pub(crate) fn remove_dir_all_safe(path: &Path) -> Result<(), String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot inspect {}: {error}", path.display())),
    };
    if !meta.file_type().is_dir() {
        return std::fs::remove_file(path)
            .map_err(|error| format!("cannot remove {}: {error}", path.display()));
    }
    let Some(parent) = path.parent() else {
        return Err(format!("cannot remove root directory {}", path.display()));
    };
    flatten_remove_dir(parent, path)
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
    std::fs::set_permissions(&root, Permissions::from_mode(OWNER_RWX_MODE))
        .map_err(|error| format!("cannot chmod {}: {error}", root.display()))?;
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
        Ok(_) => {
            return std::fs::remove_file(&root)
                .map_err(|error| format!("cannot remove {}: {error}", root.display()));
        }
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

pub(crate) fn read_confined_account_auth_bytes(auth_path: &Path, limit: u64) -> Option<Vec<u8>> {
    let parent = auth_path.parent()?;
    let _dir_fd = open_dir_nofollow(parent).ok()?;
    let canonical_dir = parent.canonicalize().ok()?;
    let link_meta = std::fs::symlink_metadata(auth_path).ok()?;
    let resolved = if link_meta.file_type().is_symlink() {
        let target = auth_path.canonicalize().ok()?;
        if !target.starts_with(&canonical_dir) {
            return None;
        }
        target
    } else if link_meta.file_type().is_file() {
        auth_path.to_path_buf()
    } else {
        return None;
    };
    read_regular_nofollow(&resolved, limit).ok()
}
