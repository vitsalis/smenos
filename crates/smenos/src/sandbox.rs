use crate::config::{JUDGE_DIRECTORY_NAME, JUDGE_FILE_NAME};
use crate::fs_safe::{
    is_executable_regular_file, is_non_dir_entry_nofollow, is_regular_file, read_urandom_hex,
};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const PACKAGE_INSIDE: &str = "/package";
const DEV_NULL: &str = "/dev/null";
const GIT_ENTRY_NAME: &str = ".git";
const MASKED_PACKAGE_ENTRIES: [&str; 3] = [JUDGE_FILE_NAME, JUDGE_DIRECTORY_NAME, GIT_ENTRY_NAME];
const BWRAP_PROGRAM: &str = "bwrap";
const SYSTEMD_RUN_PROGRAM: &str = "systemd-run";
const SYSTEMCTL_PROGRAM: &str = "systemctl";
const USR_BIN_ENV: &str = "/usr/bin/env";
pub const SANDBOX_TMP: &str = "/tmp";
const SYSTEM_DIRECTORIES: [&str; 3] = ["/usr", "/etc", "/nix/store"];
const SYSTEM_LINKS: [&str; 5] = ["/bin", "/sbin", "/lib", "/lib64", "/lib32"];
const RESOLVE_DIRECTORY: &str = "/run/systemd/resolve";
const HOST_RESOLVE_FILES: [&str; 2] = [
    "/run/systemd/resolve/stub-resolv.conf",
    "/run/systemd/resolve/resolv.conf",
];
const BWRAP_MOUNT_RESERVED_PATHS: [&str; 7] = [
    "/dev",
    "/proc",
    "/results",
    "/run/smenos-proxy",
    "/run/smenos-recheck",
    "/run/smenos-proxy.sock",
    "/run/smenos-stage.sh",
];
const BWRAP_TARGET_FORBIDDEN_PREFIXES: [&str; 3] = ["/dev", "/proc", RESOLVE_DIRECTORY];
const SCOPE_TASKS_MAX_PROPERTY: &str = "TasksMax=4096";
const SCOPE_RANDOM_BYTES: usize = 8;
const SYSTEMCTL_KILL_TIMEOUT: Duration = Duration::from_secs(5);
const SYSTEMCTL_POLL_INTERVAL: Duration = Duration::from_millis(10);

static SCOPE_RANDOM_TAG: OnceLock<String> = OnceLock::new();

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

fn qualify_scope_unit_name(unit: &str) -> String {
    let tag = scope_random_tag();
    let pid = std::process::id();
    for role in ["judge", "agent"] {
        let prefix = format!("smenos-{role}-{pid}-");
        if let Some(rest) = unit.strip_prefix(&prefix) {
            if rest.starts_with(&format!("{tag}-")) {
                return unit.to_owned();
            }
            return format!("{prefix}{tag}-{rest}");
        }
    }
    unit.to_owned()
}

pub fn path_in_bwrap_reserved_prefix(path: &Path) -> bool {
    path.starts_with(SANDBOX_TMP)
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
        if let Ok(canonical) = cursor.canonicalize() {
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    ReadWrite,
}

enum BindSource {
    Host { source: PathBuf, access: Access },
    ReadOnlyTmpfs,
}

pub struct Bind {
    source: BindSource,
    target: PathBuf,
    is_package_mount: bool,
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

    pub fn package_read_only(package_directory: PathBuf) -> Self {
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

    fn is_read_write(&self) -> bool {
        matches!(
            self.source,
            BindSource::Host {
                access: Access::ReadWrite,
                ..
            }
        )
    }
}

fn sorted_dir_children(directory: &Path) -> Result<Vec<PathBuf>, String> {
    let unreadable = |error| format!("cannot read {}: {error}", directory.display());
    let mut children = Vec::new();
    for entry in std::fs::read_dir(directory).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        children.push(entry.path());
    }
    children.sort();
    Ok(children)
}

fn masked_hardlink_error(child: &Path, masked_path: &Path, is_git: bool) -> String {
    let what = if is_git { ".git files" } else { "judge files" };
    format!(
        "{} is hardlinked to {}, which would expose {what} inside the \"bwrap\" agent sandbox; replace the hardlink with a separate copy or remove {}",
        child.display(),
        masked_path.display(),
        child.display()
    )
}

pub fn package_binds_for_agent(package_directory: &Path) -> Result<Vec<Bind>, String> {
    assert!(
        package_directory.is_absolute(),
        "package directory must be absolute"
    );
    let mut direct_masks: Vec<(PathBuf, bool)> = Vec::new();
    let mut masked_inodes: BTreeMap<(u64, u64), (PathBuf, bool)> = BTreeMap::new();
    for name in MASKED_PACKAGE_ENTRIES {
        let is_git = name == GIT_ENTRY_NAME;
        let check_internal_symlinks = name == JUDGE_DIRECTORY_NAME;
        let host_path = package_directory.join(name);
        match std::fs::symlink_metadata(&host_path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "{} is a symlink, which cannot be masked in the \"bwrap\" agent sandbox; replace it with a regular file or directory, or set sandbox to \"none\"",
                    host_path.display()
                ));
            }
            Ok(metadata) if metadata.file_type().is_dir() => {
                let canonical_dir = if check_internal_symlinks {
                    Some(host_path.canonicalize().map_err(|error| {
                        format!("cannot resolve {}: {error}", host_path.display())
                    })?)
                } else {
                    None
                };
                direct_masks.push((Path::new(PACKAGE_INSIDE).join(name), true));
                let mut queue = VecDeque::from([host_path.clone()]);
                while let Some(directory) = queue.pop_front() {
                    for child in sorted_dir_children(&directory)? {
                        let child_meta = std::fs::symlink_metadata(&child).map_err(|error| {
                            format!("cannot inspect {}: {error}", child.display())
                        })?;
                        let kind = child_meta.file_type();
                        if kind.is_dir() {
                            queue.push_back(child);
                        } else if kind.is_symlink() {
                            if let Some(canonical_judge_dir) = canonical_dir.as_ref() {
                                let resolved = std::fs::canonicalize(&child).map_err(|error| {
                                    format!(
                                        "{} is a broken symlink ({error}); place real judge files directly inside {} or remove the broken symlink",
                                        child.display(),
                                        host_path.display()
                                    )
                                })?;
                                if !resolved.starts_with(canonical_judge_dir) {
                                    return Err(format!(
                                        "{} is a symlink outside {} (resolves to {}); place judge files directly inside {}, or set sandbox to \"none\"",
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
                                .or_insert((child, is_git));
                        }
                    }
                }
            }
            Ok(metadata) => {
                direct_masks.push((Path::new(PACKAGE_INSIDE).join(name), false));
                if metadata.nlink() > 1 {
                    masked_inodes
                        .entry((metadata.dev(), metadata.ino()))
                        .or_insert((host_path, is_git));
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("cannot inspect {}: {error}", host_path.display()));
            }
        }
    }

    if !masked_inodes.is_empty() {
        let mut queue: VecDeque<PathBuf> = VecDeque::new();
        for child in sorted_dir_children(package_directory)? {
            if child
                .file_name()
                .is_some_and(|name| MASKED_PACKAGE_ENTRIES.iter().any(|masked| name == *masked))
            {
                continue;
            }
            let metadata = std::fs::symlink_metadata(&child)
                .map_err(|error| format!("cannot inspect {}: {error}", child.display()))?;
            let kind = metadata.file_type();
            if kind.is_dir() {
                queue.push_back(child);
            } else if !kind.is_symlink()
                && let Some((masked_path, is_git)) =
                    masked_inodes.get(&(metadata.dev(), metadata.ino()))
            {
                return Err(masked_hardlink_error(&child, masked_path, *is_git));
            }
        }
        while let Some(directory) = queue.pop_front() {
            for child in sorted_dir_children(&directory)? {
                let metadata = std::fs::symlink_metadata(&child)
                    .map_err(|error| format!("cannot inspect {}: {error}", child.display()))?;
                let kind = metadata.file_type();
                if kind.is_dir() {
                    queue.push_back(child);
                } else if !kind.is_symlink()
                    && let Some((masked_path, is_git)) =
                        masked_inodes.get(&(metadata.dev(), metadata.ino()))
                {
                    return Err(masked_hardlink_error(&child, masked_path, *is_git));
                }
            }
        }
    }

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum NetworkPolicy {
    Isolated,
    Host,
}

enum SystemMount {
    Directory(PathBuf),
    Link { target: PathBuf, link: PathBuf },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OomPolicy {
    Continue,
    Kill,
}

impl OomPolicy {
    fn systemd_value(self) -> &'static str {
        match self {
            OomPolicy::Continue => "OOMPolicy=continue",
            OomPolicy::Kill => "OOMPolicy=kill",
        }
    }
}

pub struct MemoryLimit {
    program: PathBuf,
    systemctl: PathBuf,
    bytes: u64,
    policy: OomPolicy,
    runtime_dir: Option<PathBuf>,
}

fn runtime_dir_fallback() -> Option<PathBuf> {
    if std::env::var_os("XDG_RUNTIME_DIR").is_some()
        || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
    {
        return None;
    }
    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    let directory = PathBuf::from(format!("/run/user/{uid}"));
    directory.join("bus").exists().then_some(directory)
}

fn apply_systemd_user_env(command: &mut Command, runtime_dir: Option<&Path>) {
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

impl MemoryLimit {
    pub fn probe(bytes: u64, key: &str, policy: OomPolicy) -> Result<Self, String> {
        assert!(bytes > 0, "{key} was checked to be above zero");
        let path_variable = std::env::var("PATH").unwrap_or_default();
        let remedy = if key == "agent_memory_bytes" {
            ", or omit agent_memory_bytes to run without a memory limit"
        } else {
            ""
        };
        let Some(program) = program_find(SYSTEMD_RUN_PROGRAM, &path_variable) else {
            return Err(format!(
                "{key} is set but {SYSTEMD_RUN_PROGRAM} is not on PATH; install systemd{remedy}"
            ));
        };
        let Some(systemctl) = program_find(SYSTEMCTL_PROGRAM, &path_variable) else {
            return Err(format!(
                "{key} is set but {SYSTEMCTL_PROGRAM} is not on PATH; install systemd{remedy}"
            ));
        };
        let limit = Self {
            program,
            systemctl,
            bytes,
            policy,
            runtime_dir: runtime_dir_fallback(),
        };
        let mut probe_cmd = limit.command(Path::new("true"));
        apply_systemd_user_env(&mut probe_cmd, limit.runtime_dir.as_deref());
        let output = probe_cmd
            .output()
            .map_err(|error| format!("cannot run {SYSTEMD_RUN_PROGRAM}: {error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            let fix = if key == "agent_memory_bytes" {
                "fix user systemd, raise agent_memory_bytes, or omit agent_memory_bytes"
            } else {
                "fix user systemd or raise the memory_bytes limit"
            };
            return Err(if detail.is_empty() {
                format!(
                    "{key} needs `systemd-run --user --scope`, which failed ({}); {fix}",
                    output.status
                )
            } else {
                format!("{key} needs `systemd-run --user --scope`, which failed: {detail}; {fix}")
            });
        }
        Ok(limit)
    }

    pub fn command(&self, program: &Path) -> Command {
        self.command_in_unit(program, None)
    }

    pub fn command_in_unit(&self, program: &Path, unit: Option<&str>) -> Command {
        let mut command = Command::new(&self.program);
        if let Some(directory) = &self.runtime_dir {
            command.env("XDG_RUNTIME_DIR", directory);
        }
        command.args(["--user", "--scope", "--quiet", "--collect"]);
        if let Some(unit) = unit {
            let qualified = qualify_scope_unit_name(unit);
            command.arg(format!("--unit={qualified}"));
        }
        command.args([
            "-p",
            &format!("MemoryMax={}", self.bytes),
            "-p",
            "MemorySwapMax=0",
            "-p",
            SCOPE_TASKS_MAX_PROPERTY,
            "-p",
            self.policy.systemd_value(),
        ]);
        if self.policy == OomPolicy::Kill {
            command.args(["-p", "KillSignal=SIGKILL"]);
        }
        command.arg("--").arg(program);
        command
    }

    pub fn kill_unit(&self, unit: &str) {
        let qualified = qualify_scope_unit_name(unit);
        let mut command = Command::new(&self.systemctl);
        apply_systemd_user_env(&mut command, self.runtime_dir.as_deref());
        let Ok(mut child) = command
            .args([
                "--user",
                "kill",
                "--kill-whom=all",
                "-s",
                "KILL",
                &qualified,
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return;
        };
        let deadline = Instant::now() + SYSTEMCTL_KILL_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    std::thread::sleep(SYSTEMCTL_POLL_INTERVAL);
                }
            }
        }
    }
}

pub fn host_command(program: &Path, memory: Option<&MemoryLimit>, unit: Option<&str>) -> Command {
    match memory {
        Some(limit) => limit.command_in_unit(program, unit),
        None => Command::new(program),
    }
}

pub struct Bwrap {
    program: PathBuf,
    env_program: Option<PathBuf>,
    system: Vec<SystemMount>,
    path: Vec<PathBuf>,
}

pub struct Confinement<'a> {
    pub binds: Vec<Bind>,
    pub tmp: &'a Path,
    pub workdir: &'a Path,
    pub path_first: Option<&'a Path>,
}

fn program_find(name: &str, path_variable: &str) -> Option<PathBuf> {
    path_variable
        .split(':')
        .filter(|directory| !directory.is_empty())
        .map(|directory| Path::new(directory).join(name))
        .find(|candidate| is_executable_regular_file(candidate))
}

fn system_mounts() -> Result<Vec<SystemMount>, String> {
    let mut mounts = Vec::new();
    for directory in SYSTEM_DIRECTORIES {
        if Path::new(directory).is_dir() {
            mounts.push(SystemMount::Directory(PathBuf::from(directory)));
        }
    }
    for link in SYSTEM_LINKS {
        let path = Path::new(link);
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target = std::fs::read_link(path)
                    .map_err(|error| format!("cannot read the link {link}: {error}"))?;
                mounts.push(SystemMount::Link {
                    target,
                    link: path.to_path_buf(),
                });
            }
            Ok(metadata) if metadata.is_dir() => {
                mounts.push(SystemMount::Directory(path.to_path_buf()));
            }
            Ok(_) | Err(_) => {}
        }
    }
    Ok(mounts)
}

fn validate_confinement_sources(tmp: &Path, binds: &[Bind]) -> Result<(), String> {
    assert!(tmp.is_absolute(), "a sandbox tmp path is relative");
    if is_non_dir_entry_nofollow(tmp) {
        return Err(format!(
            "sandbox /tmp source {} is not a directory",
            tmp.display()
        ));
    }
    let resolved_tmp = resolve_via_existing_ancestor(tmp);
    let mut writable_sources: Vec<(&Path, PathBuf)> = Vec::new();
    let mut readonly_sources: Vec<(&Path, PathBuf)> = Vec::new();
    for bind in binds {
        if let BindSource::Host { source, access } = &bind.source {
            assert!(source.is_absolute(), "a sandbox bind source is relative");
            let resolved = resolve_via_existing_ancestor(source);
            match access {
                Access::ReadWrite => writable_sources.push((source.as_path(), resolved)),
                Access::ReadOnly => readonly_sources.push((source.as_path(), resolved)),
            }
        }
    }
    for (rw_raw, rw_resolved) in &writable_sources {
        if tmp.starts_with(rw_raw)
            || rw_raw.starts_with(tmp)
            || resolved_tmp.starts_with(rw_resolved)
            || rw_resolved.starts_with(&resolved_tmp)
        {
            return Err(format!(
                "sandbox /tmp source {} overlaps writable bind source {}",
                tmp.display(),
                rw_raw.display()
            ));
        }
        for (ro_raw, ro_resolved) in &readonly_sources {
            if ro_raw.starts_with(rw_raw) || ro_resolved.starts_with(rw_resolved) {
                return Err(format!(
                    "read-only sandbox bind source {} lies inside writable bind source {}",
                    ro_raw.display(),
                    rw_raw.display()
                ));
            }
        }
    }
    Ok(())
}

impl Bwrap {
    pub fn find() -> Result<Self, String> {
        let path_variable = std::env::var("PATH").unwrap_or_default();
        let Some(program) = program_find(BWRAP_PROGRAM, &path_variable) else {
            return Err(format!(
                "sandbox is \"bwrap\" but {BWRAP_PROGRAM} is not on PATH; install bubblewrap, or set sandbox to \"none\" to run every agent with the supervisor's own access"
            ));
        };
        let env_candidate = Path::new(USR_BIN_ENV);
        let env_program = is_executable_regular_file(env_candidate)
            .then(|| env_candidate.to_path_buf())
            .or_else(|| program_find("env", &path_variable));
        let system = system_mounts()?;
        let mut path: Vec<PathBuf> = Vec::new();
        for entry in path_variable.split(':').filter(|entry| !entry.is_empty()) {
            let Ok(resolved) = std::fs::canonicalize(entry) else {
                continue;
            };
            let visible = system.iter().any(|mount| match mount {
                SystemMount::Directory(directory) => resolved.starts_with(directory),
                SystemMount::Link { .. } => false,
            });
            if visible && !path.contains(&resolved) {
                path.push(resolved);
            }
        }
        Ok(Self {
            program,
            env_program,
            system,
            path,
        })
    }

    fn system_holds(&self, path: &Path) -> bool {
        self.system.iter().any(|mount| match mount {
            SystemMount::Directory(directory) => path.starts_with(directory),
            SystemMount::Link { .. } => false,
        })
    }

    pub fn overlaps_system(&self, path: &Path) -> bool {
        let resolve = Path::new(RESOLVE_DIRECTORY);
        path.starts_with(resolve)
            || resolve.starts_with(path)
            || BWRAP_MOUNT_RESERVED_PATHS.iter().any(|reserved| {
                let reserved = Path::new(reserved);
                path.starts_with(reserved) || reserved.starts_with(path)
            })
            || self.system.iter().any(|mount| match mount {
                SystemMount::Directory(directory) => {
                    path.starts_with(directory) || directory.starts_with(path)
                }
                SystemMount::Link { link, .. } => path.starts_with(link) || link.starts_with(path),
            })
    }

    pub fn is_system_or_tmp(&self, path: &Path) -> bool {
        is_bwrap_reserved_path(path) || self.system_holds(path)
    }

    pub fn command(
        &self,
        confinement: Confinement,
        env: &[(&str, &OsStr)],
        memory: Option<&MemoryLimit>,
        unit: Option<&str>,
        program: &Path,
        arguments: &[&OsStr],
    ) -> Result<Command, String> {
        self.build_command(
            confinement,
            NetworkPolicy::Isolated,
            env,
            memory,
            unit,
            program,
            arguments,
        )
    }

    pub fn command_with_host_network(
        &self,
        confinement: Confinement,
        env: &[(&str, &OsStr)],
        memory: Option<&MemoryLimit>,
        unit: Option<&str>,
        program: &Path,
        arguments: &[&OsStr],
    ) -> Result<Command, String> {
        self.build_command(
            confinement,
            NetworkPolicy::Host,
            env,
            memory,
            unit,
            program,
            arguments,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal command builder takes full sandbox specification"
    )]
    fn build_command(
        &self,
        confinement: Confinement,
        network: NetworkPolicy,
        env: &[(&str, &OsStr)],
        memory: Option<&MemoryLimit>,
        unit: Option<&str>,
        program: &Path,
        arguments: &[&OsStr],
    ) -> Result<Command, String> {
        validate_confinement_sources(confinement.tmp, &confinement.binds)?;
        let mut binds = confinement.binds;
        binds.retain(|bind| bind.is_read_write() || !self.system_holds(&bind.target));
        binds.sort_by_key(|bind| bind.target.components().count());
        let path = confinement
            .path_first
            .into_iter()
            .chain(self.path.iter().map(PathBuf::as_path));
        let Ok(path) = std::env::join_paths(path) else {
            return Err(
                "the run directory's path holds a colon, so it cannot be on PATH; move the run directory"
                    .to_owned(),
            );
        };
        let mut command = match memory {
            Some(limit) => match &self.env_program {
                Some(env_prog) => {
                    let mut command = limit.command_in_unit(env_prog, unit);
                    apply_systemd_user_env(&mut command, limit.runtime_dir.as_deref());
                    command.arg("-i").arg(&self.program);
                    command
                }
                None => {
                    let mut command = limit.command_in_unit(&self.program, unit);
                    apply_systemd_user_env(&mut command, limit.runtime_dir.as_deref());
                    command
                }
            },
            None => {
                let mut command = Command::new(&self.program);
                command.env_clear();
                command
            }
        };
        command.args(["--unshare-pid", "--unshare-ipc", "--new-session"]);
        if matches!(network, NetworkPolicy::Isolated) {
            command.arg("--unshare-net");
        }
        command.arg("--die-with-parent");
        for mount in &self.system {
            match mount {
                SystemMount::Directory(directory) => {
                    command.arg("--ro-bind").arg(directory).arg(directory);
                }
                SystemMount::Link { target, link } => {
                    command.arg("--symlink").arg(target).arg(link);
                }
            }
        }
        if matches!(network, NetworkPolicy::Host) {
            for resolve_file in HOST_RESOLVE_FILES {
                let resolve_path = Path::new(resolve_file);
                if is_regular_file(resolve_path) {
                    command.arg("--ro-bind").arg(resolve_path).arg(resolve_path);
                }
            }
        }
        command.args([
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/dev/shm",
            "--remount-ro",
            "/dev",
            "--bind",
        ]);
        command.arg(confinement.tmp).arg(SANDBOX_TMP);
        let mut remount_ro_targets: Vec<&Path> = Vec::new();
        for bind in &binds {
            assert!(
                bind.target.is_absolute(),
                "a sandbox bind target is relative"
            );
            if !bind.is_package_mount && bind.target.starts_with(PACKAGE_INSIDE) {
                return Err(format!(
                    "{} is inside {PACKAGE_INSIDE}, which the sandbox mounts for the problem package; move it outside {PACKAGE_INSIDE}, or set sandbox to \"none\"",
                    bind.target.display()
                ));
            }
            if bind.target.starts_with(SANDBOX_TMP)
                || BWRAP_TARGET_FORBIDDEN_PREFIXES
                    .iter()
                    .any(|prefix| bind.target.starts_with(prefix))
                || self.system_holds(&bind.target)
            {
                return Err(format!(
                    "{} is inside {SANDBOX_TMP} or a system directory, which the sandbox mounts itself; move it, or set sandbox to \"none\"",
                    bind.target.display()
                ));
            }
            match &bind.source {
                BindSource::Host { source, access } => {
                    assert!(source.is_absolute(), "a sandbox bind source is relative");
                    command
                        .arg(match access {
                            Access::ReadOnly => "--ro-bind",
                            Access::ReadWrite => "--bind",
                        })
                        .arg(source)
                        .arg(&bind.target);
                }
                BindSource::ReadOnlyTmpfs => {
                    command.arg("--tmpfs").arg(&bind.target);
                    remount_ro_targets.push(&bind.target);
                }
            }
        }
        for target in remount_ro_targets.into_iter().rev() {
            command.arg("--remount-ro").arg(target);
        }
        command.args(["--remount-ro", "/"]);
        command.arg("--clearenv");
        command.arg("--setenv").arg("PATH").arg(&path);
        for (key, value) in env {
            command.arg("--setenv").arg(key).arg(value);
        }
        command.arg("--chdir").arg(confinement.workdir).arg("--");
        command.arg(program).args(arguments);
        Ok(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_safe::remove_dir_all_safe;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn build_command_rejects_tmp_or_readonly_overlap_with_writable_source() {
        let Ok(bwrap) = Bwrap::find() else {
            return;
        };
        let base = Path::new("/var/tmp").join(format!(
            "smenos-sandbox-unit-{}-{}",
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let rw = base.join("session");
        let inside_tmp = rw.join("tmp");
        let sibling_tmp = base.join("agent-tmp");
        let inside_ro = rw.join("readonly-dir");
        let symlink_tmp = base.join("symlink-tmp");
        for dir in [&rw, &inside_tmp, &sibling_tmp, &inside_ro] {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::os::unix::fs::symlink(&sibling_tmp, &symlink_tmp);

        let err_tmp_inside = bwrap.command(
            Confinement {
                binds: vec![Bind::read_write(rw.clone())],
                tmp: &inside_tmp,
                workdir: &rw,
                path_first: None,
            },
            &[],
            None,
            None,
            Path::new("/bin/true"),
            &[],
        );
        assert!(
            matches!(&err_tmp_inside, Err(msg) if msg.contains("overlaps writable bind source"))
        );

        let err_tmp_ancestor = bwrap.command(
            Confinement {
                binds: vec![Bind::read_write(rw.clone())],
                tmp: &base,
                workdir: &rw,
                path_first: None,
            },
            &[],
            None,
            None,
            Path::new("/bin/true"),
            &[],
        );
        assert!(
            matches!(&err_tmp_ancestor, Err(msg) if msg.contains("overlaps writable bind source"))
        );

        let err_tmp_symlink = bwrap.command(
            Confinement {
                binds: vec![Bind::read_write(rw.clone())],
                tmp: &symlink_tmp,
                workdir: &rw,
                path_first: None,
            },
            &[],
            None,
            None,
            Path::new("/bin/true"),
            &[],
        );
        assert!(matches!(&err_tmp_symlink, Err(msg) if msg.contains("is not a directory")));

        let err_ro_inside_rw = bwrap.command(
            Confinement {
                binds: vec![
                    Bind::read_write(rw.clone()),
                    Bind::read_only_mapped(inside_ro, PathBuf::from("/results")),
                ],
                tmp: &sibling_tmp,
                workdir: &rw,
                path_first: None,
            },
            &[],
            None,
            None,
            Path::new("/bin/true"),
            &[],
        );
        assert!(
            matches!(&err_ro_inside_rw, Err(msg) if msg.contains("lies inside writable bind source"))
        );

        let ok_disjoint = bwrap.command(
            Confinement {
                binds: vec![Bind::read_write(rw.clone())],
                tmp: &sibling_tmp,
                workdir: &rw,
                path_first: None,
            },
            &[],
            None,
            None,
            Path::new("/bin/true"),
            &[],
        );
        assert!(ok_disjoint.is_ok());

        let _ = remove_dir_all_safe(&base);
    }
}
