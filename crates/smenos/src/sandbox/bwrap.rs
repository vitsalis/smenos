use super::{
    Access, BWRAP_MOUNT_RESERVED_PATHS, BWRAP_PROGRAM, BWRAP_TARGET_FORBIDDEN_PREFIXES, Bind,
    BindSource, Confinement, HOST_RESOLVE_FILES, NetworkPolicy, PACKAGE_INSIDE, RESOLVE_DIRECTORY,
    ResourceLimit, SANDBOX_TMP, SYSTEM_DIRECTORIES, SYSTEM_LINKS, USR_BIN_ENV,
    apply_systemd_user_env, new_command, path_has_overlay_metachar, paths_overlap_either,
    program_find, resolve_via_existing_ancestor,
};
use crate::fs_safe::{
    ensure_dir_exists, file_write_atomic, is_executable_regular_file, is_non_dir_entry_nofollow,
    is_real_dir_nofollow, is_regular_file, read_urandom_hex, remove_dir_all_safe,
    symlink_metadata_nofollow,
};
use crate::session_dir::paths_overlap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

enum SystemMount {
    Directory(PathBuf),
    Link { target: PathBuf, link: PathBuf },
}

pub struct Bwrap {
    program: PathBuf,
    env_program: Option<PathBuf>,
    system: Vec<SystemMount>,
    path: Vec<PathBuf>,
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
            let Ok(resolved) = std::fs::canonicalize(Path::new(entry)) else {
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
        paths_overlap(path, Path::new(RESOLVE_DIRECTORY))
            || BWRAP_MOUNT_RESERVED_PATHS
                .iter()
                .any(|reserved| paths_overlap(path, Path::new(reserved)))
            || self.system.iter().any(|mount| match mount {
                SystemMount::Directory(directory) => paths_overlap(path, directory),
                SystemMount::Link { link, .. } => paths_overlap(path, link),
            })
    }

    fn base_probe_command(&self) -> Command {
        let mut command = new_command(&self.program);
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
                    apply_systemd_user_env(&mut command, limit.systemd_runtime_dir());
                    command.arg("-i").arg(&self.program);
                    command
                }
                None => {
                    let mut command = limit.command_in_unit(&self.program, unit);
                    apply_systemd_user_env(&mut command, limit.systemd_runtime_dir());
                    command
                }
            },
            None => {
                let mut command = new_command(&self.program);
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
    use super::super::BATON_INSIDE;
    use super::*;

    #[test]
    fn build_command_rejects_tmp_or_readonly_overlap_and_permits_session_overlay_upper() {
        let Ok(bwrap) = Bwrap::find() else {
            return;
        };
        let base =
            Path::new("/var/tmp").join(format!("smenos-sandbox-unit-{}", std::process::id()));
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
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::os::unix::fs::symlink(&sibling_tmp, &symlink_tmp);
        let build = |binds: Vec<Bind>, tmp: &Path, workdir: &Path| {
            bwrap.command(
                Confinement {
                    binds,
                    tmp,
                    workdir,
                    path_first: None,
                },
                &[],
                None,
                None,
                Path::new("/bin/true"),
                &[],
            )
        };

        let err_tmp_inside = build(vec![Bind::read_write(rw.clone())], &inside_tmp, &rw);
        assert!(
            matches!(&err_tmp_inside, Err(msg) if msg.contains("overlaps writable bind source"))
        );

        let err_tmp_ancestor = build(vec![Bind::read_write(rw.clone())], &base, &rw);
        assert!(
            matches!(&err_tmp_ancestor, Err(msg) if msg.contains("overlaps writable bind source"))
        );

        let err_tmp_symlink = build(vec![Bind::read_write(rw.clone())], &symlink_tmp, &rw);
        assert!(matches!(&err_tmp_symlink, Err(msg) if msg.contains("is not a directory")));

        let err_ro_inside_rw = build(
            vec![
                Bind::read_write(rw.clone()),
                Bind::read_only_mapped(inside_ro, PathBuf::from(BATON_INSIDE)),
            ],
            &sibling_tmp,
            &rw,
        );
        assert!(
            matches!(&err_ro_inside_rw, Err(msg) if msg.contains("lies inside writable bind source"))
        );

        let err_ovl_workdir_inside_rw = build(
            vec![
                Bind::overlay(
                    lower.clone(),
                    work_upper.clone(),
                    rw.join("bad-ovl-work"),
                    work_upper.clone(),
                ),
                Bind::read_write(rw.clone()),
            ],
            &sibling_tmp,
            &work_upper,
        );
        assert!(
            matches!(&err_ovl_workdir_inside_rw, Err(msg) if msg.contains("overlaps writable bind source"))
        );

        let ok_overlay = build(
            vec![
                Bind::overlay(lower, work_upper.clone(), ovl_workdir, work_upper.clone()),
                Bind::read_write(rw),
            ],
            &sibling_tmp,
            &work_upper,
        );
        assert!(ok_overlay.is_ok());

        let ro_inside_tmp = sibling_tmp.join("nested-ro");
        let _ = std::fs::create_dir_all(&ro_inside_tmp);
        for ro in [ro_inside_tmp, base.clone()] {
            let err = build(
                vec![Bind::read_only_mapped(ro, PathBuf::from(BATON_INSIDE))],
                &sibling_tmp,
                &sibling_tmp,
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
