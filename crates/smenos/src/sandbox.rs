use crate::config::{
    JUDGE_DIRECTORY_NAME, MANIFEST_FILE_NAME, PUBLIC_DIRECTORY_NAME, Package,
    REFEREE_DIRECTORY_NAME, scrub_proxy_env,
};
use crate::fs_safe::{
    canonicalize_dir_or_file, collect_tree_inodes, ensure_dir_exists, file_write_atomic,
    is_executable_regular_file, is_non_dir_entry_nofollow, is_real_dir_nofollow, is_regular_file,
    proc_self_uid, read_link_nofollow, read_urandom_hex, remove_dir_all_safe,
    scan_tree_no_escaping_symlinks_or_forbidden_inodes, sorted_dir_children_safe,
    symlink_metadata_nofollow,
};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const PACKAGE_INSIDE: &str = "/package";
pub const SUBMISSION_INSIDE: &str = "/submission";
pub const BATON_INSIDE: &str = "/baton";
const DEV_NULL: &str = "/dev/null";
const GIT_ENTRY_NAME: &str = ".git";
const MASKED_JUDGE_PACKAGE_ENTRIES: [&str; 3] =
    [MANIFEST_FILE_NAME, REFEREE_DIRECTORY_NAME, GIT_ENTRY_NAME];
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
const BWRAP_MOUNT_RESERVED_PATHS: [&str; 6] = [
    "/dev",
    "/proc",
    SUBMISSION_INSIDE,
    BATON_INSIDE,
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
    for role in ["judge", "agent", "referee"] {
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
        if let Ok(canonical) = canonicalize_dir_or_file(cursor) {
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

fn path_has_overlay_metachar(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .iter()
        .any(|byte| *byte == b',' || *byte == b':')
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    ReadWrite,
}

enum BindSource {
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

    fn is_read_write(&self) -> bool {
        matches!(
            self.source,
            BindSource::Host {
                access: Access::ReadWrite,
                ..
            } | BindSource::Overlay { .. }
        )
    }
}

pub fn package_binds_for_agent(package: &Package) -> Result<Vec<Bind>, String> {
    assert!(
        package.directory.is_absolute(),
        "package directory must be absolute"
    );
    match &package.public_dir {
        Some(public_dir) => {
            assert!(
                public_dir.is_absolute(),
                "package public directory must be absolute"
            );
            let mut forbidden_inodes =
                collect_tree_inodes(&package.directory.join(JUDGE_DIRECTORY_NAME))?;
            for entry in [REFEREE_DIRECTORY_NAME, MANIFEST_FILE_NAME, GIT_ENTRY_NAME] {
                forbidden_inodes.extend(collect_tree_inodes(&package.directory.join(entry))?);
            }
            scan_tree_no_escaping_symlinks_or_forbidden_inodes(public_dir, &forbidden_inodes)?;
            Ok(vec![Bind::package_read_only(public_dir.clone())])
        }
        None => Ok(vec![Bind::masked_package_tmpfs(PathBuf::from(
            PACKAGE_INSIDE,
        ))]),
    }
}

fn masked_judge_hardlink_error(child: &Path, masked_path: &Path, entry_name: &str) -> String {
    format!(
        "{} is hardlinked to {}, which would expose {entry_name} inside the \"bwrap\" judge sandbox; replace the hardlink with a separate copy or remove {}",
        child.display(),
        masked_path.display(),
        child.display()
    )
}

pub fn package_binds_for_judge(package_directory: &Path) -> Result<Vec<Bind>, String> {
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
                    "{} is a symlink, which cannot be masked in the \"bwrap\" judge sandbox; replace it with a regular file or directory, or set judge.sandbox to \"none\"",
                    host_path.display()
                ));
            }
            Ok(metadata) if metadata.file_type().is_dir() => {
                let canonical_dir = if check_internal_symlinks {
                    Some(canonicalize_dir_or_file(&host_path).map_err(|error| {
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
                                    canonicalize_dir_or_file(&child).map_err(|error| {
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
                    return Err(masked_judge_hardlink_error(
                        &child,
                        masked_path,
                        masked_name,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum NetworkPolicy {
    Isolated,
    Host,
}

enum SystemMount {
    Directory(PathBuf),
    Link { target: PathBuf, link: PathBuf },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum SystemdArgMode {
    NoExpandFlag,
    EscapeDollar,
    Literal,
}

#[derive(Clone)]
pub struct ResourceLimit {
    program: PathBuf,
    systemctl: PathBuf,
    bytes: Option<u64>,
    cpus: Option<f64>,
    oom_policy: OomPolicy,
    runtime_dir: Option<PathBuf>,
    arg_mode: SystemdArgMode,
}

fn runtime_dir_fallback() -> Option<PathBuf> {
    if std::env::var_os("XDG_RUNTIME_DIR").is_some()
        || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
    {
        return None;
    }
    let uid = proc_self_uid()?;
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

impl ResourceLimit {
    pub fn new(
        bytes: Option<u64>,
        cpus: Option<f64>,
        oom_policy: OomPolicy,
    ) -> Result<Option<Self>, String> {
        let key = match (bytes.is_some(), cpus.is_some(), oom_policy) {
            (false, false, _) => return Ok(None),
            (true, false, OomPolicy::Continue) => "agent_memory_bytes",
            (true, false, OomPolicy::Kill) => "memory_bytes",
            (false, true, _) => "agent_cpus",
            (true, true, _) => "agent_memory_bytes and agent_cpus",
        };
        Self::probe_resources(bytes, cpus, key, oom_policy)
    }

    pub fn probe_resources(
        bytes: Option<u64>,
        cpus: Option<f64>,
        key: &str,
        oom_policy: OomPolicy,
    ) -> Result<Option<Self>, String> {
        if bytes.is_none() && cpus.is_none() {
            return Ok(None);
        }
        if let Some(b) = bytes
            && b == 0
        {
            return Err(format!("{key} is 0; give bytes above zero"));
        }
        if let Some(c) = cpus
            && (!c.is_finite() || c < 0.01 || (c * 100.0).round() < 1.0)
        {
            return Err(format!(
                "{key} is {c}; give a finite number of at least 0.01"
            ));
        }
        let path_variable = std::env::var("PATH").unwrap_or_default();
        let remedy = if key.starts_with("agent_") {
            format!(", or omit {key} to run without a resource limit")
        } else {
            String::new()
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
        let mut limit = Self {
            program,
            systemctl,
            bytes,
            cpus,
            oom_policy,
            runtime_dir: runtime_dir_fallback(),
            arg_mode: SystemdArgMode::NoExpandFlag,
        };
        let run_probe = |cfg: &Self, prog: &Path, args: &[&str]| {
            let mut cmd = cfg.command(prog);
            cmd.args(args);
            apply_systemd_user_env(&mut cmd, cfg.runtime_dir.as_deref());
            cmd.output()
                .map_err(|error| format!("cannot run {SYSTEMD_RUN_PROGRAM}: {error}"))
        };
        let mut output = run_probe(&limit, Path::new("true"), &[])?;
        if !output.status.success() {
            limit.arg_mode = SystemdArgMode::Literal;
            output = run_probe(&limit, Path::new("true"), &[])?;
            if output.status.success()
                && run_probe(
                    &limit,
                    Path::new("sh"),
                    &["-c", "printf %s \"$1\"", "_", "$$"],
                )
                .is_ok_and(|out| out.status.success() && out.stdout == b"$")
            {
                limit.arg_mode = SystemdArgMode::EscapeDollar;
            }
        }
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            let fix = if key.starts_with("agent_") {
                format!("fix user systemd or adjust the resource limit, or omit {key}")
            } else {
                "fix user systemd or adjust the resource limit".to_owned()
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
        Ok(Some(limit))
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
        if self.arg_mode == SystemdArgMode::NoExpandFlag {
            command.arg("--expand-environment=no");
        }
        if let Some(unit) = unit {
            let qualified = qualify_scope_unit_name(unit);
            command.arg(format!("--unit={qualified}"));
        }
        command.args(["-p", SCOPE_TASKS_MAX_PROPERTY]);
        if let Some(bytes) = self.bytes {
            command.args([
                "-p",
                &format!("MemoryMax={bytes}"),
                "-p",
                "MemorySwapMax=0",
                "-p",
                self.oom_policy.systemd_value(),
            ]);
            if self.oom_policy == OomPolicy::Kill {
                command.args(["-p", "KillSignal=SIGKILL"]);
            }
        }
        if let Some(cpus) = self.cpus {
            let pct = (cpus * 100.0).round() as u64;
            assert!(
                pct >= 1,
                "validated CPUQuota percentage must be at least 1%"
            );
            command.args(["-p", &format!("CPUQuota={pct}%")]);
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
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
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
    let escaped;
    let script_arg = if resource.is_some_and(|r| r.arg_mode == SystemdArgMode::EscapeDollar) {
        escaped = command_line.replace('$', "$$");
        escaped.as_str()
    } else {
        command_line
    };
    command.args(["-c", "--", script_arg]).current_dir(cwd);
    for (key, value) in env {
        command.env(key, value);
    }
    command
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot start command {command_line:?}: {error}"))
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
        match symlink_metadata_nofollow(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target = read_link_nofollow(path)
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

fn paths_overlap_either(
    left_raw: &Path,
    left_resolved: &Path,
    right_raw: &Path,
    right_resolved: &Path,
) -> bool {
    left_raw.starts_with(right_raw)
        || right_raw.starts_with(left_raw)
        || left_resolved.starts_with(right_resolved)
        || right_resolved.starts_with(left_resolved)
}

type ResolvedSource<'a> = (&'a Path, PathBuf);
type OverlaySources<'a> = (ResolvedSource<'a>, ResolvedSource<'a>, ResolvedSource<'a>);

fn validate_confinement_sources(tmp: &Path, binds: &[Bind]) -> Result<(), String> {
    assert!(tmp.is_absolute(), "a sandbox tmp path is relative");
    if is_non_dir_entry_nofollow(tmp) {
        return Err(format!(
            "sandbox /tmp source {} is not a directory",
            tmp.display()
        ));
    }
    let resolved_tmp = resolve_via_existing_ancestor(tmp);
    let mut writable_sources: Vec<ResolvedSource<'_>> = Vec::new();
    let mut readonly_sources: Vec<ResolvedSource<'_>> = Vec::new();
    let mut overlays: Vec<OverlaySources<'_>> = Vec::new();
    for bind in binds {
        match &bind.source {
            BindSource::Host { source, access } => {
                assert!(source.is_absolute(), "a sandbox bind source is relative");
                let resolved = resolve_via_existing_ancestor(source);
                match access {
                    Access::ReadWrite => writable_sources.push((source.as_path(), resolved)),
                    Access::ReadOnly => readonly_sources.push((source.as_path(), resolved)),
                }
            }
            BindSource::ReadOnlyTmpfs => {}
            BindSource::Overlay {
                lower,
                upper,
                workdir,
            } => {
                assert!(lower.is_absolute(), "a sandbox overlay lower is relative");
                assert!(upper.is_absolute(), "a sandbox overlay upper is relative");
                assert!(
                    workdir.is_absolute(),
                    "a sandbox overlay workdir is relative"
                );
                for (label, dir) in [
                    ("overlay lower", lower.as_path()),
                    ("overlay upper", upper.as_path()),
                    ("overlay workdir", workdir.as_path()),
                ] {
                    if path_has_overlay_metachar(dir) {
                        return Err(format!(
                            "sandbox {label} {} contains ',' or ':', which overlayfs mount options forbid",
                            dir.display()
                        ));
                    }
                    if is_non_dir_entry_nofollow(dir) {
                        return Err(format!(
                            "sandbox {label} {} is not a directory",
                            dir.display()
                        ));
                    }
                }
                overlays.push((
                    (lower.as_path(), resolve_via_existing_ancestor(lower)),
                    (upper.as_path(), resolve_via_existing_ancestor(upper)),
                    (workdir.as_path(), resolve_via_existing_ancestor(workdir)),
                ));
            }
        }
    }
    for (ro_raw, ro_resolved) in &readonly_sources {
        if paths_overlap_either(tmp, &resolved_tmp, ro_raw, ro_resolved) {
            return Err(format!(
                "sandbox /tmp source {} overlaps read-only bind source {}",
                tmp.display(),
                ro_raw.display()
            ));
        }
    }
    for (rw_raw, rw_resolved) in &writable_sources {
        if paths_overlap_either(tmp, &resolved_tmp, rw_raw, rw_resolved) {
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
    for ((low_raw, low_res), (up_raw, up_res), (wk_raw, wk_res)) in &overlays {
        for (label, raw_p, res_p) in [
            ("overlay lower", *low_raw, low_res.as_path()),
            ("overlay upper", *up_raw, up_res.as_path()),
            ("overlay workdir", *wk_raw, wk_res.as_path()),
        ] {
            if paths_overlap_either(tmp, &resolved_tmp, raw_p, res_p) {
                return Err(format!(
                    "sandbox /tmp source {} overlaps {label} {}",
                    tmp.display(),
                    raw_p.display()
                ));
            }
        }
        if paths_overlap_either(low_raw, low_res, up_raw, up_res) {
            return Err(format!(
                "sandbox overlay lower {} overlaps overlay upper {}",
                low_raw.display(),
                up_raw.display()
            ));
        }
        if paths_overlap_either(low_raw, low_res, wk_raw, wk_res) {
            return Err(format!(
                "sandbox overlay lower {} overlaps overlay workdir {}",
                low_raw.display(),
                wk_raw.display()
            ));
        }
        if paths_overlap_either(up_raw, up_res, wk_raw, wk_res) {
            return Err(format!(
                "sandbox overlay upper {} overlaps overlay workdir {}",
                up_raw.display(),
                wk_raw.display()
            ));
        }
        for (rw_raw, rw_res) in &writable_sources {
            if paths_overlap_either(low_raw, low_res, rw_raw, rw_res) {
                return Err(format!(
                    "sandbox overlay lower {} overlaps writable bind source {}",
                    low_raw.display(),
                    rw_raw.display()
                ));
            }
            if paths_overlap_either(wk_raw, wk_res, rw_raw, rw_res) {
                return Err(format!(
                    "sandbox overlay workdir {} overlaps writable bind source {}",
                    wk_raw.display(),
                    rw_raw.display()
                ));
            }
        }
        for (ro_raw, ro_res) in &readonly_sources {
            if ro_raw.starts_with(up_raw) || ro_res.starts_with(up_res) {
                return Err(format!(
                    "read-only sandbox bind source {} lies inside overlay upper {}",
                    ro_raw.display(),
                    up_raw.display()
                ));
            }
            if paths_overlap_either(wk_raw, wk_res, ro_raw, ro_res) {
                return Err(format!(
                    "sandbox overlay workdir {} overlaps read-only bind source {}",
                    wk_raw.display(),
                    ro_raw.display()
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
            let Ok(resolved) = canonicalize_dir_or_file(Path::new(entry)) else {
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

    fn base_probe_command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.env_clear();
        command.args([
            "--unshare-pid",
            "--unshare-ipc",
            "--new-session",
            "--unshare-net",
            "--die-with-parent",
        ]);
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
        command.args(["--proc", "/proc", "--dev", "/dev"]);
        command
    }

    pub fn probe() -> Result<Self, String> {
        let bwrap = Self::find()?;
        let mut command = bwrap.base_probe_command();
        command.args(["--remount-ro", "/", "--", "/bin/sh", "-c", ":"]);
        let output = command
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("cannot run {BWRAP_PROGRAM}: {error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(if detail.is_empty() {
                format!("bwrap sandbox probe failed ({})", output.status)
            } else {
                format!("bwrap sandbox probe failed: {detail}")
            });
        }
        Ok(bwrap)
    }

    pub fn supports_overlay(&self, probe_parent: &Path) -> bool {
        if !probe_parent.is_absolute() || path_has_overlay_metachar(probe_parent) {
            return false;
        }
        if !is_real_dir_nofollow(probe_parent).unwrap_or(false) {
            return false;
        }
        let probe_root = probe_parent.join(format!(
            ".smenos-overlay-probe-{}-{}",
            std::process::id(),
            read_urandom_hex(6)
        ));
        let lower = probe_root.join("lower");
        let upper = probe_root.join("upper");
        let work = probe_root.join("work");
        let setup_ok = ensure_dir_exists(&lower).is_ok()
            && ensure_dir_exists(&upper).is_ok()
            && ensure_dir_exists(&work).is_ok()
            && file_write_atomic(&lower.join("probe"), b"ok").is_ok();
        if !setup_ok {
            let _ = remove_dir_all_safe(&probe_root);
            return false;
        }
        let mut command = self.base_probe_command();
        command.args(["--dir", "/mnt"]);
        command
            .arg("--overlay-src")
            .arg(&lower)
            .arg("--overlay")
            .arg(&upper)
            .arg(&work)
            .arg("/mnt")
            .args([
                "--remount-ro",
                "/",
                "--",
                "/bin/sh",
                "-c",
                "test -f /mnt/probe && : > /mnt/written",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let supported = command
            .status()
            .is_ok_and(|status| status.success() && is_regular_file(&upper.join("written")));
        let _ = remove_dir_all_safe(&probe_root);
        supported
    }

    pub fn command(
        &self,
        confinement: Confinement,
        env: &[(&str, &OsStr)],
        memory: Option<&ResourceLimit>,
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
        memory: Option<&ResourceLimit>,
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
        memory: Option<&ResourceLimit>,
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
                BindSource::Overlay {
                    lower,
                    upper,
                    workdir,
                } => {
                    assert!(lower.is_absolute(), "a sandbox overlay lower is relative");
                    assert!(upper.is_absolute(), "a sandbox overlay upper is relative");
                    assert!(
                        workdir.is_absolute(),
                        "a sandbox overlay workdir is relative"
                    );
                    command
                        .arg("--overlay-src")
                        .arg(lower)
                        .arg("--overlay")
                        .arg(upper)
                        .arg(workdir)
                        .arg(&bind.target);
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
    use crate::fs_safe::create_dir_all_regular;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn build_command_rejects_tmp_or_readonly_overlap_and_permits_session_overlay_upper() {
        let Ok(bwrap) = Bwrap::find() else {
            return;
        };
        let base = Path::new("/var/tmp").join(format!(
            "smenos-sandbox-unit-{}-{}",
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let rw = base.join("session");
        let work_upper = rw.join("work");
        let lower = base.join("pkg-workspace");
        let ovl_workdir = base.join("agent-overlay-work");
        let inside_tmp = rw.join("tmp");
        let sibling_tmp = base.join("agent-tmp");
        let inside_ro = rw.join("readonly-dir");
        let symlink_tmp = base.join("symlink-tmp");
        for dir in [
            &rw,
            &work_upper,
            &lower,
            &ovl_workdir,
            &inside_tmp,
            &sibling_tmp,
            &inside_ro,
        ] {
            let _ = create_dir_all_regular(dir);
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
                    Bind::read_only_mapped(inside_ro, PathBuf::from(BATON_INSIDE)),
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

        let err_ovl_workdir_inside_rw = bwrap.command(
            Confinement {
                binds: vec![
                    Bind::overlay(
                        lower.clone(),
                        work_upper.clone(),
                        rw.join("bad-ovl-work"),
                        work_upper.clone(),
                    ),
                    Bind::read_write(rw.clone()),
                ],
                tmp: &sibling_tmp,
                workdir: &work_upper,
                path_first: None,
            },
            &[],
            None,
            None,
            Path::new("/bin/true"),
            &[],
        );
        assert!(
            matches!(&err_ovl_workdir_inside_rw, Err(msg) if msg.contains("overlaps writable bind source"))
        );

        let ok_overlay = bwrap.command(
            Confinement {
                binds: vec![
                    Bind::overlay(lower, work_upper.clone(), ovl_workdir, work_upper.clone()),
                    Bind::read_write(rw),
                ],
                tmp: &sibling_tmp,
                workdir: &work_upper,
                path_first: None,
            },
            &[],
            None,
            None,
            Path::new("/bin/true"),
            &[],
        );
        assert!(ok_overlay.is_ok());

        let ro_inside_tmp = sibling_tmp.join("nested-ro");
        let _ = create_dir_all_regular(&ro_inside_tmp);
        for ro in [ro_inside_tmp, base.clone()] {
            let err = bwrap.command(
                Confinement {
                    binds: vec![Bind::read_only_mapped(ro, PathBuf::from(BATON_INSIDE))],
                    tmp: &sibling_tmp,
                    workdir: &sibling_tmp,
                    path_first: None,
                },
                &[],
                None,
                None,
                Path::new("/bin/true"),
                &[],
            );
            assert!(
                matches!(&err, Err(msg) if msg.contains("overlaps read-only bind source")),
                "expected tmp/readonly overlap error, got: {:?}",
                err.err()
            );
        }

        let _ = remove_dir_all_safe(&base);
    }
}
