mod bwrap;
mod resource;
mod seatbelt;

pub use bwrap::Bwrap;
pub use resource::{
    OomPolicy, ResourceLimit, kill_tracked_scope, register_spawned_scope,
    untrack_scope_without_kill,
};
pub use seatbelt::{
    Seatbelt, SeatbeltSpec, is_seatbelt_reserved_path, judge_denied_package_paths,
    referee_allowed_package_dirs, validate_agent_public_package,
};

use crate::config::{
    JUDGE_DIRECTORY_NAME, MANIFEST_FILE_NAME, PUBLIC_DIRECTORY_NAME, Package,
    REFEREE_DIRECTORY_NAME, scrub_proxy_env,
};
use crate::fs_safe::{
    collect_tree_inodes, is_executable_regular_file, is_real_dir_nofollow, read_urandom_hex,
    scan_tree_no_escaping_symlinks_or_forbidden_inodes, sorted_dir_children_safe,
    symlink_metadata_nofollow,
};
use crate::session_dir::paths_overlap;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
#[cfg(target_os = "linux")]
use std::time::Duration;

pub const PACKAGE_INSIDE: &str = "/package";
pub const SUBMISSION_INSIDE: &str = "/submission";
pub const BATON_INSIDE: &str = "/baton";
pub const REFEREE_STATE_INSIDE: &str = "/referee-state";
const DEV_NULL: &str = "/dev/null";
pub(super) const GIT_ENTRY_NAME: &str = ".git";
pub(super) const MASKED_JUDGE_PACKAGE_ENTRIES: [&str; 3] =
    [MANIFEST_FILE_NAME, REFEREE_DIRECTORY_NAME, GIT_ENTRY_NAME];
pub(super) const BWRAP_PROGRAM: &str = "bwrap";
#[cfg(target_os = "linux")]
pub(super) const SYSTEMD_RUN_PROGRAM: &str = "systemd-run";
#[cfg(target_os = "linux")]
pub(super) const SYSTEMCTL_PROGRAM: &str = "systemctl";
pub(super) const USR_BIN_ENV: &str = "/usr/bin/env";
pub const SANDBOX_TMP: &str = "/tmp";
pub(super) const SYSTEM_DIRECTORIES: [&str; 3] = ["/usr", "/etc", "/nix/store"];
pub(super) const SYSTEM_LINKS: [&str; 5] = ["/bin", "/sbin", "/lib", "/lib64", "/lib32"];
pub(super) const RESOLVE_DIRECTORY: &str = "/run/systemd/resolve";
pub(super) const HOST_RESOLVE_FILES: [&str; 2] = [
    "/run/systemd/resolve/stub-resolv.conf",
    "/run/systemd/resolve/resolv.conf",
];
pub(super) const BWRAP_MOUNT_RESERVED_PATHS: [&str; 7] = [
    "/dev",
    "/proc",
    SUBMISSION_INSIDE,
    BATON_INSIDE,
    REFEREE_STATE_INSIDE,
    "/run/smenos-proxy.sock",
    "/run/smenos-stage.sh",
];
pub(super) const BWRAP_TARGET_FORBIDDEN_PREFIXES: [&str; 3] = ["/dev", "/proc", RESOLVE_DIRECTORY];
#[cfg(target_os = "linux")]
pub(super) const SCOPE_TASKS_MAX_PROPERTY: &str = "TasksMax=4096";
const SCOPE_RANDOM_BYTES: usize = 8;
#[cfg(target_os = "linux")]
pub(super) const SYSTEMCTL_KILL_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(target_os = "linux")]
pub(super) const SYSTEMCTL_POLL_INTERVAL: Duration = Duration::from_millis(10);

static SCOPE_RANDOM_TAG: OnceLock<String> = OnceLock::new();

pub(super) fn new_command(program: &Path) -> Command {
    Command::new(program)
}

fn scope_random_tag() -> &'static str {
    SCOPE_RANDOM_TAG.get_or_init(|| read_urandom_hex(SCOPE_RANDOM_BYTES))
}

pub fn next_scope_unit_name(role: &str, seq: u64) -> String {
    format!(
        "smenos-{role}-{}-{}-{seq}.scope",
        std::process::id(),
        scope_random_tag()
    )
}

fn path_in_bwrap_reserved_prefix(path: &Path) -> bool {
    path.starts_with(SANDBOX_TMP)
        || path.starts_with("/private/tmp")
        || path.starts_with(PACKAGE_INSIDE)
        || path.starts_with(RESOLVE_DIRECTORY)
        || SYSTEM_DIRECTORIES
            .iter()
            .any(|directory| path.starts_with(directory))
        || SYSTEM_LINKS.iter().any(|link| path.starts_with(link))
        || BWRAP_MOUNT_RESERVED_PATHS
            .iter()
            .any(|reserved| path.starts_with(reserved))
}

pub fn resolve_via_existing_ancestor(path: &Path) -> PathBuf {
    let mut suffix = Vec::new();
    let mut cursor = path;
    loop {
        if let Ok(canonical) = std::fs::canonicalize(cursor) {
            let mut resolved = canonical;
            for part in suffix.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        let Some(name) = cursor.file_name() else {
            return path.to_path_buf();
        };
        suffix.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            return path.to_path_buf();
        };
        cursor = parent;
    }
}

pub fn is_bwrap_reserved_path(path: &Path) -> bool {
    if path_in_bwrap_reserved_prefix(path) {
        return true;
    }
    let resolved = resolve_via_existing_ancestor(path);
    path_in_bwrap_reserved_prefix(&resolved)
}

pub(crate) fn path_has_overlay_metachar(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .iter()
        .any(|byte| *byte == b',' || *byte == b':')
}

pub(super) fn paths_overlap_either(
    left_raw: &Path,
    left_resolved: &Path,
    right_raw: &Path,
    right_resolved: &Path,
) -> bool {
    paths_overlap(left_raw, right_raw) || paths_overlap(left_resolved, right_resolved)
}

pub(super) fn program_find(name: &str, path_variable: &str) -> Option<PathBuf> {
    path_variable
        .split(':')
        .filter(|directory| !directory.is_empty())
        .map(|directory| Path::new(directory).join(name))
        .find(|candidate| is_executable_regular_file(candidate))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    ReadOnly,
    ReadWrite,
}

pub(super) enum BindSource {
    Host {
        source: PathBuf,
        access: Access,
    },
    ReadOnlyTmpfs,
    Overlay {
        lower: PathBuf,
        upper: PathBuf,
        workdir: PathBuf,
    },
}

pub struct Bind {
    pub(super) source: BindSource,
    pub(super) target: PathBuf,
    pub(super) is_package_mount: bool,
}

impl Bind {
    pub fn read_only(path: PathBuf) -> Self {
        Self {
            source: BindSource::Host {
                source: path.clone(),
                access: Access::ReadOnly,
            },
            target: path,
            is_package_mount: false,
        }
    }

    pub fn read_only_mapped(source: PathBuf, target: PathBuf) -> Self {
        Self {
            source: BindSource::Host {
                source,
                access: Access::ReadOnly,
            },
            target,
            is_package_mount: false,
        }
    }

    fn package_read_only(package_directory: PathBuf) -> Self {
        Self {
            source: BindSource::Host {
                source: package_directory,
                access: Access::ReadOnly,
            },
            target: PathBuf::from(PACKAGE_INSIDE),
            is_package_mount: true,
        }
    }

    pub fn read_write(path: PathBuf) -> Self {
        Self {
            source: BindSource::Host {
                source: path.clone(),
                access: Access::ReadWrite,
            },
            target: path,
            is_package_mount: false,
        }
    }

    pub fn read_write_mapped(source: PathBuf, target: PathBuf) -> Self {
        Self {
            source: BindSource::Host {
                source,
                access: Access::ReadWrite,
            },
            target,
            is_package_mount: false,
        }
    }

    pub fn overlay(lower: PathBuf, upper: PathBuf, workdir: PathBuf, target: PathBuf) -> Self {
        Self {
            source: BindSource::Overlay {
                lower,
                upper,
                workdir,
            },
            target,
            is_package_mount: false,
        }
    }

    fn masked_package_file(target: PathBuf) -> Self {
        Self {
            source: BindSource::Host {
                source: PathBuf::from(DEV_NULL),
                access: Access::ReadOnly,
            },
            target,
            is_package_mount: true,
        }
    }

    fn masked_package_tmpfs(target: PathBuf) -> Self {
        Self {
            source: BindSource::ReadOnlyTmpfs,
            target,
            is_package_mount: true,
        }
    }

    fn package_subdir_read_only(source: PathBuf, subdir: &str) -> Self {
        Self {
            source: BindSource::Host {
                source,
                access: Access::ReadOnly,
            },
            target: Path::new(PACKAGE_INSIDE).join(subdir),
            is_package_mount: true,
        }
    }

    pub(super) fn is_read_write(&self) -> bool {
        matches!(
            self.source,
            BindSource::Host {
                access: Access::ReadWrite,
                ..
            } | BindSource::Overlay { .. }
        )
    }
}

pub struct Confinement<'a> {
    pub binds: Vec<Bind>,
    pub tmp: &'a Path,
    pub workdir: &'a Path,
    pub path_first: Option<&'a Path>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NetworkPolicy {
    Isolated,
    Host,
}

pub fn package_binds_for_agent(package: &Package) -> Result<Vec<Bind>, String> {
    match validate_agent_public_package(package)? {
        Some(public_dir) => Ok(vec![Bind::package_read_only(public_dir)]),
        None => Ok(vec![Bind::masked_package_tmpfs(PathBuf::from(
            PACKAGE_INSIDE,
        ))]),
    }
}

pub(super) fn validate_judge_package_masks(
    package_directory: &Path,
    sandbox_label: &str,
) -> Result<Vec<(PathBuf, bool)>, String> {
    assert!(
        package_directory.is_absolute(),
        "package directory must be absolute"
    );
    let mut direct_masks: Vec<(PathBuf, bool)> = Vec::new();
    let mut masked_inodes: BTreeMap<(u64, u64), (PathBuf, &'static str)> = BTreeMap::new();
    for name in MASKED_JUDGE_PACKAGE_ENTRIES {
        let check_internal_symlinks = name == REFEREE_DIRECTORY_NAME;
        let host_path = package_directory.join(name);
        match symlink_metadata_nofollow(&host_path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "{} is a symlink, which cannot be masked in the {sandbox_label:?} judge sandbox; replace it with a regular file or directory, or set judge.sandbox to \"none\"",
                    host_path.display()
                ));
            }
            Ok(metadata) if metadata.file_type().is_dir() => {
                let canonical_dir = if check_internal_symlinks {
                    Some(std::fs::canonicalize(&host_path).map_err(|error| {
                        format!("cannot resolve {}: {error}", host_path.display())
                    })?)
                } else {
                    None
                };
                direct_masks.push((Path::new(PACKAGE_INSIDE).join(name), true));
                let mut queue = VecDeque::from([host_path.clone()]);
                while let Some(directory) = queue.pop_front() {
                    for child in sorted_dir_children_safe(&directory)? {
                        let child_meta = symlink_metadata_nofollow(&child).map_err(|error| {
                            format!("cannot inspect {}: {error}", child.display())
                        })?;
                        let kind = child_meta.file_type();
                        if kind.is_dir() {
                            queue.push_back(child);
                        } else if kind.is_symlink() {
                            if let Some(canonical_ref_dir) = canonical_dir.as_ref() {
                                let resolved =
                                    std::fs::canonicalize(&child).map_err(|error| {
                                        format!(
                                            "{} is a broken symlink ({error}); place files directly inside {} or remove the broken symlink",
                                            child.display(),
                                            host_path.display()
                                        )
                                    })?;
                                if !resolved.starts_with(canonical_ref_dir) {
                                    return Err(format!(
                                        "{} is a symlink outside {} (resolves to {}); place referee files directly inside {}, or set judge.sandbox to \"none\"",
                                        child.display(),
                                        host_path.display(),
                                        resolved.display(),
                                        host_path.display()
                                    ));
                                }
                            }
                        } else if child_meta.nlink() > 1 {
                            masked_inodes
                                .entry((child_meta.dev(), child_meta.ino()))
                                .or_insert((child, name));
                        }
                    }
                }
            }
            Ok(metadata) => {
                direct_masks.push((Path::new(PACKAGE_INSIDE).join(name), false));
                if metadata.nlink() > 1 {
                    masked_inodes
                        .entry((metadata.dev(), metadata.ino()))
                        .or_insert((host_path, name));
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("cannot inspect {}: {error}", host_path.display()));
            }
        }
    }

    if !masked_inodes.is_empty() {
        let mut queue = VecDeque::from([(package_directory.to_path_buf(), true)]);
        while let Some((directory, is_root)) = queue.pop_front() {
            for child in sorted_dir_children_safe(&directory)? {
                if is_root
                    && child.file_name().is_some_and(|name| {
                        MASKED_JUDGE_PACKAGE_ENTRIES
                            .iter()
                            .any(|masked| name == *masked)
                    })
                {
                    continue;
                }
                let metadata = symlink_metadata_nofollow(&child)
                    .map_err(|error| format!("cannot inspect {}: {error}", child.display()))?;
                let kind = metadata.file_type();
                if kind.is_dir() {
                    queue.push_back((child, false));
                } else if !kind.is_symlink()
                    && let Some((masked_path, masked_name)) =
                        masked_inodes.get(&(metadata.dev(), metadata.ino()))
                {
                    return Err(format!(
                        "{} is hardlinked to {}, which would expose {masked_name} inside the {sandbox_label:?} judge sandbox; replace the hardlink with a separate copy or remove {}",
                        child.display(),
                        masked_path.display(),
                        child.display()
                    ));
                }
            }
        }
    }
    Ok(direct_masks)
}

pub fn package_binds_for_judge(package_directory: &Path) -> Result<Vec<Bind>, String> {
    let direct_masks = validate_judge_package_masks(package_directory, "bwrap")?;
    let mut binds = Vec::with_capacity(1 + direct_masks.len());
    binds.push(Bind::package_read_only(package_directory.to_path_buf()));
    for (target, is_dir) in direct_masks {
        if is_dir {
            binds.push(Bind::masked_package_tmpfs(target));
        } else {
            binds.push(Bind::masked_package_file(target));
        }
    }
    Ok(binds)
}

pub fn package_binds_for_referee(package_directory: &Path) -> Result<Vec<Bind>, String> {
    assert!(
        package_directory.is_absolute(),
        "package directory must be absolute"
    );
    let mut forbidden_for_referee =
        collect_tree_inodes(&package_directory.join(JUDGE_DIRECTORY_NAME))?;
    forbidden_for_referee.extend(collect_tree_inodes(
        &package_directory.join(MANIFEST_FILE_NAME),
    )?);
    forbidden_for_referee.extend(collect_tree_inodes(
        &package_directory.join(GIT_ENTRY_NAME),
    )?);

    let mut binds = vec![Bind::masked_package_tmpfs(PathBuf::from(PACKAGE_INSIDE))];

    let public_dir = package_directory.join(PUBLIC_DIRECTORY_NAME);
    if is_real_dir_nofollow(&public_dir)? {
        let mut forbidden_for_public = forbidden_for_referee.clone();
        forbidden_for_public.extend(collect_tree_inodes(
            &package_directory.join(REFEREE_DIRECTORY_NAME),
        )?);
        scan_tree_no_escaping_symlinks_or_forbidden_inodes(&public_dir, &forbidden_for_public)?;
        binds.push(Bind::package_subdir_read_only(
            public_dir,
            PUBLIC_DIRECTORY_NAME,
        ));
    }

    let referee_dir = package_directory.join(REFEREE_DIRECTORY_NAME);
    if is_real_dir_nofollow(&referee_dir)? {
        scan_tree_no_escaping_symlinks_or_forbidden_inodes(&referee_dir, &forbidden_for_referee)?;
        binds.push(Bind::package_subdir_read_only(
            referee_dir,
            REFEREE_DIRECTORY_NAME,
        ));
    }

    Ok(binds)
}

pub(super) fn apply_systemd_user_env(command: &mut Command, runtime_dir: Option<&Path>) {
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    if let Some(directory) = runtime_dir {
        command.env("XDG_RUNTIME_DIR", directory);
    } else if let Some(directory) = std::env::var_os("XDG_RUNTIME_DIR") {
        command.env("XDG_RUNTIME_DIR", directory);
    }
    if let Some(bus) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") {
        command.env("DBUS_SESSION_BUS_ADDRESS", bus);
    }
}

pub fn host_command(program: &Path, memory: Option<&ResourceLimit>, unit: Option<&str>) -> Command {
    match memory {
        Some(limit) => limit.command_in_unit(program, unit),
        None => Command::new(program),
    }
}

pub fn spawn_host_shell_command(
    command_line: &str,
    cwd: &Path,
    env: &[(&str, &OsStr)],
    resource: Option<&ResourceLimit>,
    unit: Option<&str>,
) -> Result<Child, String> {
    let mut command = host_command(Path::new("sh"), resource, unit);
    scrub_proxy_env(&mut command);
    #[cfg(target_os = "linux")]
    let escaped;
    #[cfg(target_os = "linux")]
    let script_arg =
        if resource.is_some_and(|r| r.arg_mode == resource::SystemdArgMode::EscapeDollar) {
            escaped = command_line.replace('$', "$$");
            escaped.as_str()
        } else {
            command_line
        };
    #[cfg(target_os = "macos")]
    let script_arg = command_line;
    command.args(["-c", "--", script_arg]).current_dir(cwd);
    for (key, value) in env {
        command.env(key, value);
    }
    let child = command
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start command {command_line:?}: {error}"))?;
    register_spawned_scope(unit, child.id(), resource, false);
    Ok(child)
}

#[cfg(target_os = "macos")]
pub(super) struct PsEntry {
    pub ppid: u32,
    pub pgid: u32,
    pub rss_bytes: u64,
    pub lstart: String,
}

#[cfg(target_os = "macos")]
fn run_sysctl_u64(key: &str) -> Option<u64> {
    let output = Command::new("/usr/sbin/sysctl")
        .args(["-n", key])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    std::str::from_utf8(&output.stdout)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
}

#[cfg(target_os = "macos")]
pub fn macos_physical_memory_bytes() -> Option<u64> {
    static CACHED: OnceLock<Option<u64>> = OnceLock::new();
    *CACHED.get_or_init(|| run_sysctl_u64("hw.memsize"))
}

#[cfg(target_os = "macos")]
pub(super) fn macos_maxprocperuid() -> Option<u64> {
    static CACHED: OnceLock<Option<u64>> = OnceLock::new();
    *CACHED.get_or_init(|| run_sysctl_u64("kern.maxprocperuid"))
}

#[cfg(target_os = "macos")]
pub(super) fn macos_ps_snapshot() -> Option<BTreeMap<u32, PsEntry>> {
    let mut map = BTreeMap::new();
    let output = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,pgid=,rss=,lstart="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut iter = trimmed.split_whitespace();
        let (Some(pid_s), Some(ppid_s), Some(pgid_s), Some(rss_s)) =
            (iter.next(), iter.next(), iter.next(), iter.next())
        else {
            continue;
        };
        let (Ok(pid), Ok(ppid), Ok(pgid), Ok(rss_kib)) = (
            pid_s.parse::<u32>(),
            ppid_s.parse::<u32>(),
            pgid_s.parse::<u32>(),
            rss_s.parse::<u64>(),
        ) else {
            continue;
        };
        let lstart: Vec<&str> = iter.collect();
        if lstart.is_empty() {
            continue;
        }
        map.insert(
            pid,
            PsEntry {
                ppid,
                pgid,
                rss_bytes: rss_kib.saturating_mul(1024),
                lstart: lstart.join(" "),
            },
        );
    }
    (!map.is_empty()).then_some(map)
}

#[cfg(target_os = "macos")]
pub(super) fn macos_footprint_bytes(pids: &[u32]) -> BTreeMap<u32, u64> {
    let mut map = BTreeMap::new();
    if pids.is_empty() {
        return map;
    }
    let mut cmd = Command::new("/usr/bin/footprint");
    cmd.args(["--noCategories", "-f", "bytes", "-p"]);
    for pid in pids {
        cmd.arg(pid.to_string());
    }
    let Ok(output) = cmd.stdin(Stdio::null()).stderr(Stdio::null()).output() else {
        return map;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut current_pid: Option<u32> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((before_bracket_end, after_bracket)) = trimmed.split_once("]:")
            && let Some((_, pid_str)) = before_bracket_end.rsplit_once('[')
            && let Ok(pid) = pid_str.parse::<u32>()
        {
            current_pid = Some(pid);
            if let Some((_, fp_rest)) = after_bracket.split_once("Footprint:")
                && let Some(num_str) = fp_rest.split_whitespace().next()
                && let Ok(bytes) = num_str.parse::<u64>()
            {
                map.entry(pid).or_insert(bytes);
            }
            continue;
        }
        if let Some(pid) = current_pid
            && trimmed.starts_with("phys_footprint:")
            && let Some((_, rest)) = trimmed.split_once(':')
            && let Some(num_str) = rest.split_whitespace().next()
            && let Ok(bytes) = num_str.parse::<u64>()
        {
            map.insert(pid, bytes);
        }
    }
    map
}

#[cfg(target_os = "macos")]
pub(super) fn macos_kill_targets(pgids: &[u32], pids: &[u32]) {
    if !pgids.is_empty() {
        let mut cmd = Command::new("/bin/kill");
        cmd.args(["-KILL", "--"]);
        for pgid in pgids {
            if *pgid > 1 {
                cmd.arg(format!("-{pgid}"));
            }
        }
        let _ = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if !pids.is_empty() {
        let mut cmd = Command::new("/bin/kill");
        cmd.args(["-KILL", "--"]);
        for pid in pids {
            if *pid > 1 {
                cmd.arg(pid.to_string());
            }
        }
        let _ = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}
