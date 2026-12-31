use super::{
    GIT_ENTRY_NAME, MASKED_JUDGE_PACKAGE_ENTRIES, new_command, paths_overlap_either, program_find,
    resolve_via_existing_ancestor, validate_judge_package_masks,
};
use crate::config::{
    JUDGE_DIRECTORY_NAME, MANIFEST_FILE_NAME, PUBLIC_DIRECTORY_NAME, Package,
    REFEREE_DIRECTORY_NAME,
};
use crate::fs_safe::{
    collect_tree_inodes, has_control_char, is_executable_regular_file, is_non_dir_entry_nofollow,
    is_real_dir_nofollow, is_regular_file, scan_tree_no_escaping_symlinks_or_forbidden_inodes,
};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";
const SANDBOX_EXEC_PROGRAM: &str = "sandbox-exec";
const SETS_ID_PERL_PATH: &str = "/usr/bin/perl";
const SETS_ID_PERL_SCRIPT: &str = "if (POSIX::getpgrp() != $$) { POSIX::setsid() >= 0 or exit 126; } exec { $ARGV[0] } @ARGV or exit 127";
const SEATBELT_SYSTEM_ROOTS: [&str; 11] = [
    "/System",
    "/usr",
    "/bin",
    "/sbin",
    "/Library/Developer",
    "/Library/Apple",
    "/opt/homebrew",
    "/nix",
    "/private/etc/ssl",
    "/private/var/db/timezone",
    "/private/var/select",
];
const SEATBELT_ROOT_LITERALS: [&str; 5] = ["/", "/etc", "/var", "/tmp", "/run"];
const SEATBELT_ETC_LITERALS: [&str; 4] = [
    "/private/etc/localtime",
    "/private/etc/passwd",
    "/private/etc/group",
    "/private/etc/hosts",
];
const SEATBELT_READ_DEVICES: [&str; 5] = [
    "/dev/null",
    "/dev/zero",
    "/dev/urandom",
    "/dev/random",
    "/dev/dtracehelper",
];
const SEATBELT_WRITE_DEVICES: [&str; 3] = ["/dev/null", "/dev/zero", "/dev/dtracehelper"];
const SEATBELT_RESERVED_PREFIXES: [&str; 12] = [
    "/System",
    "/usr",
    "/bin",
    "/sbin",
    "/Library/Developer",
    "/Library/Apple",
    "/opt/homebrew",
    "/nix",
    "/private/etc",
    "/private/var/db",
    "/private/var/select",
    "/dev",
];

pub struct Seatbelt {
    program: PathBuf,
    system_roots: Vec<PathBuf>,
    rustup_home: Option<PathBuf>,
    elan_home: Option<PathBuf>,
    path: Vec<PathBuf>,
}

pub struct SeatbeltSpec<'a> {
    pub read_only_roots: Vec<PathBuf>,
    pub read_only_files: Vec<PathBuf>,
    pub metadata_only_dirs: Vec<PathBuf>,
    pub denied_subpaths: Vec<PathBuf>,
    pub read_write_roots: Vec<PathBuf>,
    pub proxy_socket: Option<&'a Path>,
    pub allow_host_network: bool,
    pub allow_posix_sem: bool,
    pub home: &'a Path,
    pub tmp: &'a Path,
    pub workdir: &'a Path,
    pub path_first: Option<&'a Path>,
}

fn sbpl_escape_path(path: &Path) -> Result<String, String> {
    let Some(raw) = path.to_str() else {
        return Err(format!(
            "sandbox path {} is not valid UTF-8",
            path.display()
        ));
    };
    if raw.is_empty() || has_control_char(raw) {
        return Err(format!(
            "sandbox path {} contains control characters",
            path.display()
        ));
    }
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            other => escaped.push(other),
        }
    }
    Ok(escaped)
}

fn collect_ancestors(path: &Path, out: &mut BTreeSet<PathBuf>) {
    for ancestor in path.ancestors().skip(1) {
        if ancestor != Path::new("/") && !ancestor.as_os_str().is_empty() {
            out.insert(ancestor.to_path_buf());
        }
    }
}

fn optional_canonical_dir(path: PathBuf) -> Option<PathBuf> {
    if !is_real_dir_nofollow(&path).unwrap_or(false) {
        return None;
    }
    std::fs::canonicalize(path).ok()
}

fn discover_optional_user_dir(env_var: &str, home_rel: &str) -> Option<PathBuf> {
    if let Some(val) = std::env::var_os(env_var).filter(|v| !v.is_empty())
        && let Some(dir) = optional_canonical_dir(PathBuf::from(val))
    {
        return Some(dir);
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    optional_canonical_dir(PathBuf::from(home).join(home_rel))
}

pub fn is_seatbelt_reserved_path(path: &Path) -> bool {
    let check = |candidate: &Path| {
        SEATBELT_RESERVED_PREFIXES
            .iter()
            .any(|prefix| candidate.starts_with(prefix))
    };
    if check(path) {
        return true;
    }
    let resolved = resolve_via_existing_ancestor(path);
    check(&resolved)
}

pub fn validate_agent_public_package(package: &Package) -> Result<Option<PathBuf>, String> {
    assert!(
        package.directory.is_absolute(),
        "package directory must be absolute"
    );
    let Some(public_dir) = &package.public_dir else {
        return Ok(None);
    };
    assert!(
        public_dir.is_absolute(),
        "package public directory must be absolute"
    );
    let mut forbidden_inodes = collect_tree_inodes(&package.directory.join(JUDGE_DIRECTORY_NAME))?;
    for entry in [REFEREE_DIRECTORY_NAME, MANIFEST_FILE_NAME, GIT_ENTRY_NAME] {
        forbidden_inodes.extend(collect_tree_inodes(&package.directory.join(entry))?);
    }
    scan_tree_no_escaping_symlinks_or_forbidden_inodes(public_dir, &forbidden_inodes)?;
    Ok(Some(public_dir.clone()))
}

pub fn judge_denied_package_paths(package_directory: &Path) -> Result<Vec<PathBuf>, String> {
    let _ = validate_judge_package_masks(package_directory, "seatbelt")?;
    let canonical_pkg = resolve_via_existing_ancestor(package_directory);
    Ok(MASKED_JUDGE_PACKAGE_ENTRIES
        .iter()
        .map(|entry| canonical_pkg.join(entry))
        .collect())
}

pub fn referee_allowed_package_dirs(package_directory: &Path) -> Result<Vec<PathBuf>, String> {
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

    let mut allowed = Vec::new();
    let public_dir = package_directory.join(PUBLIC_DIRECTORY_NAME);
    if is_real_dir_nofollow(&public_dir)? {
        let mut forbidden_for_public = forbidden_for_referee.clone();
        forbidden_for_public.extend(collect_tree_inodes(
            &package_directory.join(REFEREE_DIRECTORY_NAME),
        )?);
        scan_tree_no_escaping_symlinks_or_forbidden_inodes(&public_dir, &forbidden_for_public)?;
        allowed.push(public_dir);
    }
    let referee_dir = package_directory.join(REFEREE_DIRECTORY_NAME);
    if is_real_dir_nofollow(&referee_dir)? {
        scan_tree_no_escaping_symlinks_or_forbidden_inodes(&referee_dir, &forbidden_for_referee)?;
        allowed.push(referee_dir);
    }
    Ok(allowed)
}

impl Seatbelt {
    pub fn find() -> Result<Self, String> {
        let path_variable = std::env::var("PATH").unwrap_or_default();
        let fixed = Path::new(SANDBOX_EXEC_PATH);
        let program = if is_executable_regular_file(fixed) {
            fixed.to_path_buf()
        } else if let Some(found) = program_find(SANDBOX_EXEC_PROGRAM, &path_variable) {
            found
        } else {
            return Err(format!(
                "sandbox is \"seatbelt\" but {SANDBOX_EXEC_PATH} is unavailable; run on macOS with sandbox-exec, or set sandbox to \"none\""
            ));
        };
        let mut system_roots = Vec::new();
        for root in SEATBELT_SYSTEM_ROOTS {
            let candidate = Path::new(root);
            if candidate.is_dir() {
                let resolved = resolve_via_existing_ancestor(candidate);
                if !system_roots.contains(&resolved) {
                    system_roots.push(resolved);
                }
            }
        }
        let rustup_home = discover_optional_user_dir("RUSTUP_HOME", ".rustup");
        if let Some(dir) = &rustup_home
            && !system_roots.contains(dir)
        {
            system_roots.push(dir.clone());
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty())
            && let Some(cargo_bin) = optional_canonical_dir(PathBuf::from(home).join(".cargo/bin"))
            && !system_roots.contains(&cargo_bin)
        {
            system_roots.push(cargo_bin);
        }
        let elan_home = discover_optional_user_dir("ELAN_HOME", ".elan");
        if let Some(dir) = &elan_home
            && !system_roots.contains(dir)
        {
            system_roots.push(dir.clone());
        }
        let mut path: Vec<PathBuf> = Vec::new();
        for entry in path_variable.split(':').filter(|entry| !entry.is_empty()) {
            let Ok(resolved) = std::fs::canonicalize(Path::new(entry)) else {
                continue;
            };
            if system_roots.iter().any(|root| resolved.starts_with(root))
                && !path.contains(&resolved)
            {
                path.push(resolved);
            }
        }
        for fallback in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
            let candidate = Path::new(fallback);
            if candidate.is_dir() {
                let resolved = resolve_via_existing_ancestor(candidate);
                if !path.contains(&resolved) {
                    path.push(resolved);
                }
            }
        }
        Ok(Self {
            program,
            system_roots,
            rustup_home,
            elan_home,
            path,
        })
    }

    pub fn overlaps_system(&self, path: &Path) -> bool {
        let resolved = resolve_via_existing_ancestor(path);
        is_seatbelt_reserved_path(path)
            || is_seatbelt_reserved_path(&resolved)
            || self
                .system_roots
                .iter()
                .any(|root| paths_overlap_either(path, &resolved, root, root))
    }

    pub fn probe() -> Result<Self, String> {
        let seatbelt = Self::find()?;
        if !is_executable_regular_file(Path::new(SETS_ID_PERL_PATH)) {
            return Err(format!(
                "sandbox is \"seatbelt\" but {SETS_ID_PERL_PATH} is unavailable for POSIX session isolation; install /usr/bin/perl or set sandbox to \"none\""
            ));
        }
        let profile = "(version 1)\n(deny default)\n(deny process-info*)\n(deny ipc*)\n(allow process-exec)\n(allow process-fork)\n(allow process-info* (target self))\n(allow sysctl-read (sysctl-name-prefix \"hw.\") (sysctl-name-prefix \"kern.os\") (sysctl-name \"vm.pagesize\"))\n(allow file-read* (literal \"/\") (subpath \"/System\") (subpath \"/usr\") (subpath \"/bin\") (subpath \"/nix\") (literal \"/dev/null\"))\n";
        let mut command = new_command(&seatbelt.program);
        command
            .env_clear()
            .current_dir("/")
            .args(["-p", profile, "--", "/bin/sh", "-c", ":"])
            .stdin(Stdio::null());
        let output = command
            .output()
            .map_err(|error| format!("cannot run {}: {error}", seatbelt.program.display()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            if detail.contains("sandbox_apply") || detail.contains("Operation not permitted") {
                return Err(format!(
                    "macOS Seatbelt probe failed ({detail}): nested `sandbox-exec` is forbidden when smenos is invoked inside an already-sandboxed process; run smenos from an unsandboxed host shell or inside a Linux Lima VM (`limactl clone base <name>`)"
                ));
            }
            return Err(if detail.is_empty() {
                format!("macOS Seatbelt probe failed ({})", output.status)
            } else {
                format!("macOS Seatbelt probe failed: {detail}")
            });
        }
        Ok(seatbelt)
    }

    pub fn build_profile(&self, spec: &SeatbeltSpec<'_>) -> Result<String, String> {
        assert!(spec.tmp.is_absolute(), "sandbox tmp path must be absolute");
        assert!(
            spec.home.is_absolute(),
            "sandbox home path must be absolute"
        );
        assert!(
            spec.workdir.is_absolute(),
            "sandbox workdir path must be absolute"
        );
        if is_non_dir_entry_nofollow(spec.tmp) {
            return Err(format!(
                "sandbox TMPDIR {} is not a directory",
                spec.tmp.display()
            ));
        }

        let mut ro_roots = Vec::with_capacity(self.system_roots.len() + spec.read_only_roots.len());
        for root in &self.system_roots {
            if !ro_roots.contains(root) {
                ro_roots.push(root.clone());
            }
        }
        let mut user_ro_roots = Vec::new();
        for root in &spec.read_only_roots {
            assert!(root.is_absolute(), "sandbox read-only root is relative");
            let resolved = resolve_via_existing_ancestor(root);
            user_ro_roots.push((root.as_path(), resolved.clone()));
            if !ro_roots.contains(&resolved) {
                ro_roots.push(resolved);
            }
        }

        let mut ro_files = Vec::new();
        for file in SEATBELT_ETC_LITERALS {
            let p = Path::new(file);
            if is_regular_file(p) || p.exists() {
                ro_files.push(PathBuf::from(file));
            }
        }
        for file in &spec.read_only_files {
            assert!(file.is_absolute(), "sandbox read-only file is relative");
            let resolved = resolve_via_existing_ancestor(file);
            if !ro_files.contains(&resolved) {
                ro_files.push(resolved);
            }
        }

        let mut rw_roots = Vec::with_capacity(spec.read_write_roots.len() + 1);
        let resolved_tmp = resolve_via_existing_ancestor(spec.tmp);
        for root in &spec.read_write_roots {
            assert!(root.is_absolute(), "sandbox writable root is relative");
            let resolved = resolve_via_existing_ancestor(root);
            if paths_overlap_either(spec.tmp, &resolved_tmp, root, &resolved)
                && resolved != resolved_tmp
            {
                return Err(format!(
                    "sandbox TMPDIR {} overlaps writable root {}",
                    spec.tmp.display(),
                    root.display()
                ));
            }
            for (ro_raw, ro_res) in &user_ro_roots {
                if ro_raw.starts_with(root) || ro_res.starts_with(&resolved) {
                    return Err(format!(
                        "read-only sandbox root {} lies inside writable root {}",
                        ro_raw.display(),
                        root.display()
                    ));
                }
            }
            if !rw_roots.contains(&resolved) {
                rw_roots.push(resolved);
            }
        }
        for (ro_raw, ro_res) in &user_ro_roots {
            if paths_overlap_either(spec.tmp, &resolved_tmp, ro_raw, ro_res) {
                return Err(format!(
                    "sandbox TMPDIR {} overlaps read-only root {}",
                    spec.tmp.display(),
                    ro_raw.display()
                ));
            }
        }
        if !rw_roots.contains(&resolved_tmp) {
            rw_roots.push(resolved_tmp);
        }

        let resolved_socket = spec.proxy_socket.map(resolve_via_existing_ancestor);
        let mut metadata_literals = BTreeSet::new();
        for root in ro_roots.iter().chain(rw_roots.iter()) {
            collect_ancestors(root, &mut metadata_literals);
        }
        for file in &ro_files {
            collect_ancestors(file, &mut metadata_literals);
        }
        for dir in &spec.metadata_only_dirs {
            let resolved = resolve_via_existing_ancestor(dir);
            collect_ancestors(&resolved, &mut metadata_literals);
            metadata_literals.insert(resolved);
        }
        if let Some(sock) = &resolved_socket {
            collect_ancestors(sock, &mut metadata_literals);
            metadata_literals.insert(sock.clone());
        }

        let mut sbpl = String::with_capacity(4096);
        sbpl.push_str(
            "(version 1)\n(deny default)\n(deny process-info*)\n(deny ipc*)\n(allow process-exec)\n(allow process-fork)\n",
        );
        sbpl.push_str("(allow signal (target same-sandbox))\n");
        sbpl.push_str("(allow process-info* (target self))\n");
        sbpl.push_str(
            "(allow sysctl-read (sysctl-name-prefix \"hw.\") (sysctl-name-prefix \"kern.os\") (sysctl-name-prefix \"machdep.cpu.\") (sysctl-name \"kern.hostname\") (sysctl-name \"kern.version\") (sysctl-name \"kern.maxfilesperproc\") (sysctl-name \"kern.argmax\") (sysctl-name \"vm.pagesize\"))\n",
        );
        if spec.allow_posix_sem {
            sbpl.push_str("(allow ipc-posix-sem* (ipc-posix-name-prefix \"/mp-\"))\n");
        }
        if !metadata_literals.is_empty() {
            sbpl.push_str("(allow file-read-metadata");
            for lit in &metadata_literals {
                let esc = sbpl_escape_path(lit)?;
                let _ = write!(sbpl, " (literal \"{esc}\")");
            }
            sbpl.push_str(")\n");
        }

        sbpl.push_str("(allow file-read*");
        for lit in SEATBELT_ROOT_LITERALS {
            let _ = write!(sbpl, " (literal \"{lit}\")");
        }
        for dev in SEATBELT_READ_DEVICES {
            let _ = write!(sbpl, " (literal \"{dev}\")");
        }
        for file in &ro_files {
            let esc = sbpl_escape_path(file)?;
            let _ = write!(sbpl, " (literal \"{esc}\")");
        }
        if spec.allow_host_network {
            sbpl.push_str(" (literal \"/private/etc/resolv.conf\")");
        }
        for root in ro_roots.iter().chain(rw_roots.iter()) {
            let esc = sbpl_escape_path(root)?;
            let _ = write!(sbpl, " (subpath \"{esc}\")");
        }
        sbpl.push_str(")\n");

        if !spec.denied_subpaths.is_empty() {
            sbpl.push_str("(deny file-read*");
            for denied in &spec.denied_subpaths {
                let resolved = resolve_via_existing_ancestor(denied);
                let esc = sbpl_escape_path(&resolved)?;
                let _ = write!(sbpl, " (literal \"{esc}\") (subpath \"{esc}\")");
            }
            sbpl.push_str(")\n");
        }

        sbpl.push_str("(allow file-write*");
        for dev in SEATBELT_WRITE_DEVICES {
            let _ = write!(sbpl, " (literal \"{dev}\")");
        }
        for root in &rw_roots {
            let esc = sbpl_escape_path(root)?;
            let _ = write!(sbpl, " (subpath \"{esc}\")");
        }
        sbpl.push_str(")\n");

        if !rw_roots.is_empty() {
            sbpl.push_str("(deny file-write-unlink file-write-create");
            for root in &rw_roots {
                let esc = sbpl_escape_path(root)?;
                let _ = write!(sbpl, " (literal \"{esc}\")");
            }
            sbpl.push_str(")\n");
        }
        sbpl.push_str("(deny file-write-flags file-write-acl)\n");

        if let Some(sock) = &resolved_socket {
            let esc = sbpl_escape_path(sock)?;
            let _ = writeln!(
                sbpl,
                "(allow network-outbound (remote unix-socket (path-literal \"{esc}\")))"
            );
        }
        if spec.allow_host_network {
            sbpl.push_str("(allow network-outbound (remote ip))\n");
            sbpl.push_str(
                "(allow network-outbound (literal \"/private/var/run/mDNSResponder\"))\n",
            );
        }
        Ok(sbpl)
    }

    pub fn command(
        &self,
        spec: SeatbeltSpec<'_>,
        env: &[(&str, &OsStr)],
        program: &Path,
        arguments: &[&OsStr],
    ) -> Result<Command, String> {
        let profile = self.build_profile(&spec)?;
        let path_iter = spec
            .path_first
            .into_iter()
            .chain(self.path.iter().map(PathBuf::as_path));
        let Ok(joined_path) = std::env::join_paths(path_iter) else {
            return Err(
                "the run directory's path holds a colon, so it cannot be on PATH; move the run directory"
                    .to_owned(),
            );
        };
        let resolved_workdir = resolve_via_existing_ancestor(spec.workdir);
        let resolved_tmp = resolve_via_existing_ancestor(spec.tmp);
        let resolved_home = resolve_via_existing_ancestor(spec.home);
        let mut command = new_command(Path::new(SETS_ID_PERL_PATH));
        command.env_clear();
        command.current_dir(&resolved_workdir);
        command.env("PATH", &joined_path);
        command.env("HOME", &resolved_home);
        command.env("TMPDIR", &resolved_tmp);
        if let Some(rustup) = &self.rustup_home {
            command.env("RUSTUP_HOME", rustup);
            command.env("CARGO_HOME", resolved_home.join(".cargo"));
        }
        if let Some(elan) = &self.elan_home {
            command.env("ELAN_HOME", elan);
        }
        for (key, value) in env {
            command.env(key, value);
        }
        command.args(["-MPOSIX", "-e", SETS_ID_PERL_SCRIPT, "--"]);
        command.arg(&self.program);
        command
            .arg("-p")
            .arg(profile)
            .arg("--")
            .arg(program)
            .args(arguments);
        Ok(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_safe::remove_dir_all_safe;

    #[test]
    fn build_profile_escapes_paths_includes_ancestors_and_omits_mach_lookup() {
        let Ok(seatbelt) = Seatbelt::find() else {
            return;
        };
        let base = std::env::temp_dir().join(format!(
            "smenos-seatbelt-unit-\"quote\"-{}",
            std::process::id()
        ));
        let rw = base.join("session");
        let work = rw.join("work");
        let home = rw.join("home");
        let tmp = base.join("tmp");
        let ro = base.join("ro");
        let sock = base.join("proxy.sock");
        for dir in [&rw, &work, &home, &tmp, &ro] {
            let _ = std::fs::create_dir_all(dir);
        }
        let spec = SeatbeltSpec {
            read_only_roots: vec![ro],
            read_only_files: Vec::new(),
            metadata_only_dirs: Vec::new(),
            denied_subpaths: Vec::new(),
            read_write_roots: vec![rw],
            proxy_socket: Some(&sock),
            allow_host_network: false,
            allow_posix_sem: false,
            home: &home,
            tmp: &tmp,
            workdir: &work,
            path_first: None,
        };
        let profile = match seatbelt.build_profile(&spec) {
            Ok(p) => p,
            Err(err) => panic!("build_profile failed: {err}"),
        };
        assert!(!profile.contains("mach-lookup"), "{profile}");
        assert!(profile.contains("(deny process-info*)"), "{profile}");
        assert!(profile.contains("(deny ipc*)"), "{profile}");
        assert!(
            profile.contains("(allow process-info* (target self))"),
            "{profile}"
        );
        assert!(
            profile.contains("(deny file-write-flags file-write-acl)"),
            "{profile}"
        );
        assert!(
            profile.contains("(deny file-write-unlink file-write-create"),
            "{profile}"
        );
        assert!(profile.contains("\\\"quote\\\""), "{profile}");
        assert!(!profile.contains("ipc-posix-sem*"), "{profile}");
        let _ = remove_dir_all_safe(&base);
    }
}
