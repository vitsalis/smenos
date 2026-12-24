use crate::config::{JUDGE_DIRECTORY_NAME, JUDGE_FILE_NAME};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const PACKAGE_INSIDE: &str = "/package";
const DEV_NULL: &str = "/dev/null";
const MASKED_PACKAGE_ENTRIES: [&str; 2] = [JUDGE_FILE_NAME, JUDGE_DIRECTORY_NAME];
const BWRAP_PROGRAM: &str = "bwrap";
const SYSTEMD_RUN_PROGRAM: &str = "systemd-run";
const SYSTEMCTL_PROGRAM: &str = "systemctl";
pub const SANDBOX_TMP: &str = "/tmp";
const SYSTEM_DIRECTORIES: [&str; 4] = ["/usr", "/etc", "/nix/store", "/run/systemd/resolve"];
const SYSTEM_LINKS: [&str; 5] = ["/bin", "/sbin", "/lib", "/lib64", "/lib32"];
const ANY_EXECUTE_BITS: u32 = 0o111;

fn path_in_bwrap_reserved_prefix(path: &Path) -> bool {
    path.starts_with(SANDBOX_TMP)
        || path.starts_with(PACKAGE_INSIDE)
        || SYSTEM_DIRECTORIES
            .iter()
            .any(|directory| path.starts_with(directory))
        || SYSTEM_LINKS.iter().any(|link| path.starts_with(link))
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

pub fn package_binds_for_agent(package_directory: &Path) -> Result<Vec<Bind>, String> {
    assert!(
        package_directory.is_absolute(),
        "package directory must be absolute"
    );
    let mut direct_masks: Vec<(PathBuf, bool)> = Vec::new();
    let mut judge_inodes: BTreeMap<(u64, u64), PathBuf> = BTreeMap::new();
    for name in MASKED_PACKAGE_ENTRIES {
        let host_path = package_directory.join(name);
        match std::fs::symlink_metadata(&host_path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "{} is a symlink, which cannot be masked in the \"bwrap\" agent sandbox; replace it with a regular file or directory, or set sandbox to \"none\"",
                    host_path.display()
                ));
            }
            Ok(metadata) if metadata.file_type().is_dir() => {
                let canonical_judge_dir = host_path
                    .canonicalize()
                    .map_err(|error| format!("cannot resolve {}: {error}", host_path.display()))?;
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
                            let resolved = std::fs::canonicalize(&child).map_err(|error| {
                                format!(
                                    "{} is a broken symlink ({error}); place real judge files directly inside {} or remove the broken symlink",
                                    child.display(),
                                    host_path.display()
                                )
                            })?;
                            if !resolved.starts_with(&canonical_judge_dir) {
                                return Err(format!(
                                    "{} is a symlink outside {} (resolves to {}); place judge files directly inside {}, or set sandbox to \"none\"",
                                    child.display(),
                                    host_path.display(),
                                    resolved.display(),
                                    host_path.display()
                                ));
                            }
                        } else if child_meta.nlink() > 1 {
                            judge_inodes
                                .entry((child_meta.dev(), child_meta.ino()))
                                .or_insert(child);
                        }
                    }
                }
            }
            Ok(metadata) => {
                direct_masks.push((Path::new(PACKAGE_INSIDE).join(name), false));
                if metadata.nlink() > 1 {
                    judge_inodes
                        .entry((metadata.dev(), metadata.ino()))
                        .or_insert(host_path);
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("cannot inspect {}: {error}", host_path.display()));
            }
        }
    }

    if !judge_inodes.is_empty() {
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
                && let Some(judge_path) = judge_inodes.get(&(metadata.dev(), metadata.ino()))
            {
                return Err(format!(
                    "{} is hardlinked to {}, which would expose judge files inside the \"bwrap\" agent sandbox; replace the hardlink with a separate copy or remove {}",
                    child.display(),
                    judge_path.display(),
                    child.display()
                ));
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
                    && let Some(judge_path) = judge_inodes.get(&(metadata.dev(), metadata.ino()))
                {
                    return Err(format!(
                        "{} is hardlinked to {}, which would expose judge files inside the \"bwrap\" agent sandbox; replace the hardlink with a separate copy or remove {}",
                        child.display(),
                        judge_path.display(),
                        child.display()
                    ));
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
    systemctl: Option<PathBuf>,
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
        let limit = Self {
            program,
            systemctl: program_find(SYSTEMCTL_PROGRAM, &path_variable),
            bytes,
            policy,
            runtime_dir: runtime_dir_fallback(),
        };
        let output = limit
            .command(Path::new("true"))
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
            command.arg(format!("--unit={unit}"));
        }
        command.args([
            "-p",
            &format!("MemoryMax={}", self.bytes),
            "-p",
            "MemorySwapMax=0",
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
        let Some(systemctl) = &self.systemctl else {
            return;
        };
        let mut command = Command::new(systemctl);
        if let Some(directory) = &self.runtime_dir {
            command.env("XDG_RUNTIME_DIR", directory);
        }
        let _ = command
            .args(["--user", "kill", "--kill-whom=all", "-s", "KILL", unit])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

pub struct Bwrap {
    program: PathBuf,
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
        .find(|candidate| {
            std::fs::metadata(candidate).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & ANY_EXECUTE_BITS != 0
            })
        })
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

impl Bwrap {
    pub fn find() -> Result<Self, String> {
        let path_variable = std::env::var("PATH").unwrap_or_default();
        let Some(program) = program_find(BWRAP_PROGRAM, &path_variable) else {
            return Err(format!(
                "sandbox is \"bwrap\" but {BWRAP_PROGRAM} is not on PATH; install bubblewrap, or set sandbox to \"none\" to run every agent with the supervisor's own access"
            ));
        };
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
        self.system.iter().any(|mount| match mount {
            SystemMount::Directory(directory) => {
                path.starts_with(directory) || directory.starts_with(path)
            }
            SystemMount::Link { link, .. } => path.starts_with(link) || link.starts_with(path),
        })
    }

    pub fn is_system_or_tmp(&self, path: &Path) -> bool {
        path.starts_with(SANDBOX_TMP) || self.system_holds(path)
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

    #[allow(clippy::too_many_arguments)]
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
            Some(limit) => limit.command_in_unit(&self.program, unit),
            None => Command::new(&self.program),
        };
        command.arg("--unshare-pid");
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
            if bind.target.starts_with(SANDBOX_TMP) || self.system_holds(&bind.target) {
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
