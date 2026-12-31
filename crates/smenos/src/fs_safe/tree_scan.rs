use super::{
    is_real_dir_nofollow, not_found_err, open_dir_nofollow, proc_fd_child_path, proc_fd_path,
    read_dir_at, sorted_dir_entry_names, symlink_metadata_nofollow,
};
use crate::config::SandboxMode;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub fn collect_tree_inodes(dir: &Path) -> Result<HashSet<(u64, u64)>, String> {
    let mut inodes = HashSet::new();
    match symlink_metadata_nofollow(dir) {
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
            let meta = symlink_metadata_nofollow(&fd_base.join(&name)).map_err(|error| {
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
    let canonical_root = allow_internal_symlinks
        .then(|| {
            dir.canonicalize()
                .map_err(|error| format!("cannot resolve {}: {error}", dir.display()))
        })
        .transpose()?;
    let host_sb = SandboxMode::default_for_host().as_str();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let dir_fd = open_dir_nofollow(&cur)?;
        for name in sorted_dir_entry_names(&dir_fd, &cur)? {
            let child_display = cur.join(&name);
            let meta = symlink_metadata_nofollow(&proc_fd_child_path(&dir_fd, &name))
                .map_err(|error| format!("cannot inspect {}: {error}", child_display.display()))?;
            let kind = meta.file_type();
            if kind.is_dir() {
                stack.push(child_display);
            } else if kind.is_symlink() {
                let Some(canonical_root) = canonical_root.as_ref() else {
                    return Err(format!(
                        "{} is a symlink; {} must contain only regular files and directories",
                        child_display.display(),
                        dir.display()
                    ));
                };
                let resolved = std::fs::canonicalize(&child_display).map_err(|error| {
                    format!(
                        "{} is a broken symlink ({error}); place files directly inside {} or remove the broken symlink",
                        child_display.display(),
                        dir.display()
                    )
                })?;
                if !resolved.starts_with(canonical_root) {
                    return Err(format!(
                        "{} is a symlink outside {} (resolves to {}); place files directly inside {}",
                        child_display.display(),
                        dir.display(),
                        resolved.display(),
                        dir.display()
                    ));
                }
            } else if !kind.is_file() {
                return Err(format!(
                    "{} is not a regular file or directory",
                    child_display.display()
                ));
            } else if forbidden_inodes.contains(&(meta.dev(), meta.ino())) {
                return Err(format!(
                    "{} is hardlinked to a protected judge, referee, manifest, or .git file, which would expose it inside the {host_sb:?} agent sandbox; remove {} if the target holds private package data, or replace the hardlink with an independent public file containing no secrets",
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
