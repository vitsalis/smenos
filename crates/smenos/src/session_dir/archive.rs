use super::{OWNER_DIR_MODE, WORK_DIRECTORY_NAME, session_directory};
use crate::config::{LEG_ARCHIVES_DIRECTORY_NAME, LEG_SUMMARY_FILE_NAME, directory_create};
use crate::fs_safe::{
    create_new_regular_in_dir_nofollow, ensure_not_directory_at, is_atomic_write_temp_name,
    open_dir_nofollow, open_regular_nofollow, proc_fd_child_path, read_dir_at, remove_dir_all_safe,
    remove_file_if_exists, symlink_metadata_nofollow, write_atomic_in_dir_nofollow,
};
use std::fs::{DirBuilder, File};
use std::io::{Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

const LEG_ARCHIVE_BYTES_MAX: u64 = 2 * 1024 * 1024;
const LEG_SUMMARY_BYTES_MAX: u64 = 32 * 1024;
const LEG_ARCHIVE_FILES_MAX: usize = 64;
const LEG_ARCHIVE_SCAN_ENTRIES_MAX: usize = 4096;
const LEG_ARCHIVE_DEPTH_MAX: usize = 8;
const LEG_ARCHIVE_FILE_MODE: u32 = 0o600;
const WORK_REL_PATH_BYTES_MAX: usize = 512;
const WORK_INVENTORY_FILES_MAX: usize = 32;
const WORK_INVENTORY_SCAN_ENTRIES_MAX: usize = 512;
const WORK_INVENTORY_DEPTH_MAX: usize = 4;

fn is_ignored_work_entry(name: &str) -> bool {
    is_atomic_write_temp_name(name) || name.starts_with(".idle.")
}

fn archive_extension_priority(rel_path: &Path) -> u8 {
    match rel_path.extension().and_then(|e| e.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("md") => 0,
        Some(ext) if ext.eq_ignore_ascii_case("json") => 1,
        Some(ext) if ext.eq_ignore_ascii_case("py") => 2,
        Some(ext) if ext.eq_ignore_ascii_case("rs") => 3,
        Some(ext) if ext.eq_ignore_ascii_case("txt") => 4,
        _ => 5,
    }
}

struct WorkCandidate {
    rel_path: PathBuf,
    rel_text: String,
    priority: u8,
    mtime_nanos: u128,
    size: u64,
}

fn collect_work_regular_files_from_fd(
    root_fd: File,
    work_dir: &Path,
    max_depth: usize,
    max_scan_entries: usize,
) -> (Vec<WorkCandidate>, bool) {
    let Ok(root_entries) = read_dir_at(&root_fd, work_dir) else {
        return (Vec::new(), false);
    };
    let mut candidates = Vec::new();
    let mut scanned: usize = 0;
    let mut truncated = false;
    let mut stack: Vec<(File, PathBuf, std::fs::ReadDir, usize)> =
        vec![(root_fd, PathBuf::new(), root_entries, 0)];
    while let Some(frame) = stack.last_mut() {
        let Some(next_entry) = frame.2.next() else {
            stack.pop();
            continue;
        };
        if scanned >= max_scan_entries {
            truncated = true;
            break;
        }
        let Ok(entry) = next_entry else {
            continue;
        };
        scanned += 1;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.is_empty() || name == "." || name == ".." || is_ignored_work_entry(&name) {
            continue;
        }
        let depth = frame.3;
        let child_rel = if frame.1.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            frame.1.join(&name)
        };
        let Some(rel_str) = child_rel.to_str() else {
            continue;
        };
        if rel_str.len() > WORK_REL_PATH_BYTES_MAX {
            truncated = true;
            continue;
        }
        let rel_text = rel_str.to_owned();
        let child_fd = proc_fd_child_path(&frame.0, &name);
        let Ok(meta) = symlink_metadata_nofollow(&child_fd) else {
            continue;
        };
        let kind = meta.file_type();
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            if depth + 1 < max_depth {
                if let Ok(sub_fd) = open_dir_nofollow(&child_fd)
                    && let Ok(sub_entries) = read_dir_at(&sub_fd, work_dir)
                {
                    stack.push((sub_fd, child_rel, sub_entries, depth + 1));
                }
            } else {
                truncated = true;
            }
        } else if kind.is_file() {
            let mtime_nanos = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            let priority = archive_extension_priority(&child_rel);
            candidates.push(WorkCandidate {
                rel_path: child_rel,
                rel_text,
                priority,
                mtime_nanos,
                size: meta.len(),
            });
        }
    }
    (candidates, truncated)
}

fn read_work_regular_nofollow_capped(
    work_root_fd: &File,
    rel_path: &Path,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let components: Vec<&str> = rel_path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let (file_name, parent_dirs) = components.split_last()?;
    let mut owned_fd: Option<File> = None;
    for dir_name in parent_dirs {
        let base = owned_fd.as_ref().unwrap_or(work_root_fd);
        let next_fd = open_dir_nofollow(&proc_fd_child_path(base, dir_name)).ok()?;
        owned_fd = Some(next_fd);
    }
    let parent_fd = owned_fd.as_ref().unwrap_or(work_root_fd);
    let file = open_regular_nofollow(&proc_fd_child_path(parent_fd, file_name)).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= max_bytes).then_some(bytes)
}

fn write_archive_regular_nofollow(archive_root_fd: &File, rel_path: &Path, bytes: &[u8]) -> bool {
    let components: Vec<&str> = rel_path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let Some((file_name, parent_dirs)) = components.split_last() else {
        return false;
    };
    let mut owned_fd: Option<File> = None;
    for dir_name in parent_dirs {
        let base = owned_fd.as_ref().unwrap_or(archive_root_fd);
        let child_fd_path = proc_fd_child_path(base, dir_name);
        let next_fd = match open_dir_nofollow(&child_fd_path) {
            Ok(fd) => fd,
            Err(_) => {
                if DirBuilder::new()
                    .mode(OWNER_DIR_MODE)
                    .create(&child_fd_path)
                    .is_err()
                {
                    return false;
                }
                let Ok(fd) = open_dir_nofollow(&child_fd_path) else {
                    return false;
                };
                fd
            }
        };
        owned_fd = Some(next_fd);
    }
    let parent_fd = owned_fd.as_ref().unwrap_or(archive_root_fd);
    let Ok(mut file) =
        create_new_regular_in_dir_nofollow(parent_fd, file_name, LEG_ARCHIVE_FILE_MODE)
    else {
        return false;
    };
    if file.write_all(bytes).is_err() {
        drop(file);
        let _ = remove_file_if_exists(&proc_fd_child_path(parent_fd, file_name));
        return false;
    }
    true
}

pub(crate) fn archive_leg_workspace(run: &Path, agent: u32, leg: u64) {
    let work_dir = session_directory(run, agent).join(WORK_DIRECTORY_NAME);
    let Ok(work_scan_fd) = open_dir_nofollow(&work_dir) else {
        return;
    };
    let Ok(work_read_fd) = open_dir_nofollow(&work_dir) else {
        return;
    };
    let archive_root = run
        .join(LEG_ARCHIVES_DIRECTORY_NAME)
        .join(agent.to_string())
        .join(leg.to_string());
    if remove_dir_all_safe(&archive_root).is_err() || directory_create(&archive_root).is_err() {
        return;
    }
    let Ok(archive_root_fd) = open_dir_nofollow(&archive_root) else {
        return;
    };
    let (mut candidates, _) = collect_work_regular_files_from_fd(
        work_scan_fd,
        &work_dir,
        LEG_ARCHIVE_DEPTH_MAX,
        LEG_ARCHIVE_SCAN_ENTRIES_MAX,
    );
    candidates.retain(|c| c.size <= LEG_ARCHIVE_BYTES_MAX);
    candidates.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| b.mtime_nanos.cmp(&a.mtime_nanos))
            .then_with(|| a.rel_text.cmp(&b.rel_text))
    });
    let mut remaining = LEG_ARCHIVE_BYTES_MAX;
    let mut attempted_files: usize = 0;
    for candidate in candidates {
        if attempted_files >= LEG_ARCHIVE_FILES_MAX {
            break;
        }
        if candidate.size > remaining {
            continue;
        }
        attempted_files += 1;
        let Some(bytes) =
            read_work_regular_nofollow_capped(&work_read_fd, &candidate.rel_path, remaining)
        else {
            continue;
        };
        if !write_archive_regular_nofollow(&archive_root_fd, &candidate.rel_path, &bytes) {
            continue;
        }
        remaining = remaining.saturating_sub(bytes.len() as u64);
        if remaining == 0 {
            break;
        }
    }
}

pub(crate) fn list_work_inventory(run: &Path, agent: u32) -> (Vec<(String, u64)>, usize, bool) {
    let work_dir = session_directory(run, agent).join(WORK_DIRECTORY_NAME);
    let Ok(work_fd) = open_dir_nofollow(&work_dir) else {
        return (Vec::new(), 0, false);
    };
    let (mut candidates, truncated) = collect_work_regular_files_from_fd(
        work_fd,
        &work_dir,
        WORK_INVENTORY_DEPTH_MAX,
        WORK_INVENTORY_SCAN_ENTRIES_MAX,
    );
    candidates.sort_by(|a, b| {
        b.mtime_nanos
            .cmp(&a.mtime_nanos)
            .then_with(|| a.rel_text.cmp(&b.rel_text))
    });
    let total = candidates.len();
    let listed = candidates
        .into_iter()
        .take(WORK_INVENTORY_FILES_MAX)
        .map(|c| (c.rel_text, c.size))
        .collect();
    (listed, total, truncated)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LegSummaryCarryover {
    Absent,
    Text(Vec<u8>),
    Oversize { actual_bytes: u64, max_bytes: u64 },
}

fn read_summary_from_dir(dir_path: &Path) -> LegSummaryCarryover {
    let Ok(dir_fd) = open_dir_nofollow(dir_path) else {
        return LegSummaryCarryover::Absent;
    };
    let Ok(file) = open_regular_nofollow(&proc_fd_child_path(&dir_fd, LEG_SUMMARY_FILE_NAME))
    else {
        return LegSummaryCarryover::Absent;
    };
    let Ok(meta) = file.metadata() else {
        return LegSummaryCarryover::Absent;
    };
    if !meta.file_type().is_file() {
        return LegSummaryCarryover::Absent;
    }
    if meta.len() > LEG_SUMMARY_BYTES_MAX {
        return LegSummaryCarryover::Oversize {
            actual_bytes: meta.len(),
            max_bytes: LEG_SUMMARY_BYTES_MAX,
        };
    }
    let mut bytes = Vec::new();
    if file
        .take(LEG_SUMMARY_BYTES_MAX.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return LegSummaryCarryover::Absent;
    }
    if bytes.len() as u64 > LEG_SUMMARY_BYTES_MAX {
        return LegSummaryCarryover::Oversize {
            actual_bytes: bytes.len() as u64,
            max_bytes: LEG_SUMMARY_BYTES_MAX,
        };
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return LegSummaryCarryover::Absent;
    };
    if text.trim().is_empty() {
        LegSummaryCarryover::Absent
    } else {
        LegSummaryCarryover::Text(bytes)
    }
}

pub(crate) fn read_leg_summary_for_carryover(run: &Path, agent: u32) -> LegSummaryCarryover {
    let work_dir = session_directory(run, agent).join(WORK_DIRECTORY_NAME);
    read_summary_from_dir(&work_dir)
}

pub(crate) fn read_archived_leg_summary_for_carryover(
    run: &Path,
    agent: u32,
    prev_leg: u64,
) -> LegSummaryCarryover {
    let archive_root = run
        .join(LEG_ARCHIVES_DIRECTORY_NAME)
        .join(agent.to_string())
        .join(prev_leg.to_string());
    read_summary_from_dir(&archive_root)
}

pub(crate) fn write_work_carryover_file(
    run: &Path,
    agent: u32,
    name: &str,
    bytes: &[u8],
) -> Result<(), String> {
    let work_dir = session_directory(run, agent).join(WORK_DIRECTORY_NAME);
    let work_fd = open_dir_nofollow(&work_dir)?;
    ensure_not_directory_at(&work_fd, &work_dir, name)?;
    write_atomic_in_dir_nofollow(&work_fd, &work_dir, name, bytes)
}
