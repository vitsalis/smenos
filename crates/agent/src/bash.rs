use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const INITIAL_WAIT_POLL: Duration = Duration::from_millis(1);
const MAX_WAIT_POLL: Duration = Duration::from_millis(10);
#[cfg(target_os = "macos")]
const GROUP_ANCHOR_HOLD: Duration = Duration::from_millis(600);
const BIN_KILL: &str = "/bin/kill";
const USR_BIN_KILL: &str = "/usr/bin/kill";
const ANY_EXECUTE_BITS: u32 = 0o111;

pub struct Outcome {
    pub text: String,
    pub exit: Option<i32>,
    pub killed: bool,
    pub seconds: f64,
    pub group: u32,
}

#[cfg(target_os = "macos")]
fn spawn_group_anchor() -> Result<std::process::Child, String> {
    Command::new("/bin/cat")
        .env_clear()
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot start group anchor /bin/cat: {error}"))
}

#[cfg(target_os = "macos")]
fn terminate_group_anchor(mut anchor: std::process::Child) {
    drop(anchor.stdin.take());
    let _ = anchor.kill();
    let _ = anchor.wait();
}

#[cfg(target_os = "macos")]
fn release_group_anchor(anchor: std::process::Child, hold_remaining: Option<Duration>) {
    match hold_remaining.filter(|rem| !rem.is_zero()) {
        Some(rem) => {
            std::thread::spawn(move || {
                std::thread::sleep(rem);
                terminate_group_anchor(anchor);
            });
        }
        None => terminate_group_anchor(anchor),
    }
}

pub fn run(
    command: &str,
    workdir: &Path,
    session: &Path,
    timeout: Duration,
    output_path: &Path,
    output_bytes_max: u64,
    kept_path: &Path,
) -> Result<Outcome, String> {
    let output_error = |error| format!("cannot use {}: {error}", output_path.display());
    let sink = OpenOptions::new()
        .create(true)
        .append(true)
        .open(output_path)
        .map_err(output_error)?;
    sink.set_len(0).map_err(output_error)?;
    let output = File::open(output_path).map_err(output_error)?;
    std::fs::remove_file(output_path).map_err(output_error)?;
    let started = Instant::now();
    #[cfg(target_os = "macos")]
    let anchor = spawn_group_anchor()?;
    #[cfg(target_os = "macos")]
    let target_pgrp = i32::try_from(anchor.id())
        .map_err(|_| format!("anchor pid {} exceeds i32::MAX", anchor.id()))?;
    #[cfg(target_os = "linux")]
    let target_pgrp = 0_i32;
    let mut child_cmd = Command::new("bash");
    child_cmd
        .arg("-c")
        .arg(command)
        .current_dir(workdir)
        .env("SMENOS_SESSION", session)
        .process_group(target_pgrp)
        .stdin(Stdio::null());
    let stdout_sink = match sink.try_clone() {
        Ok(cloned) => cloned,
        Err(err) => {
            #[cfg(target_os = "macos")]
            release_group_anchor(anchor, None);
            return Err(output_error(err));
        }
    };
    let mut child = match child_cmd.stdout(stdout_sink).stderr(sink).spawn() {
        Ok(spawned) => spawned,
        Err(error) => {
            #[cfg(target_os = "macos")]
            release_group_anchor(anchor, None);
            return Err(format!(
                "cannot start bash in {}: {error}",
                workdir.display()
            ));
        }
    };
    #[cfg(target_os = "macos")]
    let group = anchor.id();
    #[cfg(target_os = "linux")]
    let group = child.id();
    let deadline = started.checked_add(timeout);
    let mut poll = INITIAL_WAIT_POLL;
    let (status, killed) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status, false),
            Ok(None) => {
                let sleep_for = match deadline {
                    Some(deadline) => {
                        let now = Instant::now();
                        if now >= deadline {
                            let _ = child.kill();
                            let first_group_kill = kill_process_group(group);
                            #[cfg(target_os = "macos")]
                            release_group_anchor(anchor, None);
                            let status = child
                                .wait()
                                .map_err(|error| format!("cannot wait for bash: {error}"))?;
                            if first_group_kill.is_err() {
                                kill_process_group(group)?;
                            }
                            #[cfg(target_os = "macos")]
                            return finish_outcome(
                                output,
                                output_bytes_max,
                                kept_path,
                                started,
                                status,
                                true,
                                group,
                            );
                            #[cfg(target_os = "linux")]
                            break (status, true);
                        }
                        poll.min(deadline.saturating_duration_since(now))
                    }
                    None => poll,
                };
                std::thread::sleep(sleep_for);
                poll = (poll * 2).min(MAX_WAIT_POLL);
            }
            Err(error) => {
                #[cfg(target_os = "macos")]
                release_group_anchor(anchor, None);
                return Err(format!("cannot wait for bash: {error}"));
            }
        }
    };
    #[cfg(target_os = "macos")]
    {
        let rem = GROUP_ANCHOR_HOLD.checked_sub(started.elapsed());
        release_group_anchor(anchor, rem);
    }
    finish_outcome(
        output,
        output_bytes_max,
        kept_path,
        started,
        status,
        killed,
        group,
    )
}

fn finish_outcome(
    mut output: File,
    output_bytes_max: u64,
    kept_path: &Path,
    started: Instant,
    status: std::process::ExitStatus,
    killed: bool,
    group: u32,
) -> Result<Outcome, String> {
    let seconds = started.elapsed().as_secs_f64();
    let mut text = output_read(&mut output, output_bytes_max, kept_path).map_err(|error| {
        format!(
            "cannot read a command's output or keep it in {}: {error}",
            kept_path.display()
        )
    })?;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let exit = status.code();
    text.push_str(&match (killed, exit, status.signal()) {
        (true, _, _) => format!("[killed after {seconds:.1} s]"),
        (false, Some(code), _) => format!("[exit {code}, {seconds:.1} s]"),
        (false, None, Some(signal)) => format!("[signal {signal}, {seconds:.1} s]"),
        (false, None, None) => unreachable!("a process ends with a code or a signal"),
    });
    Ok(Outcome {
        text,
        exit: if killed { None } else { exit },
        killed,
        seconds,
        group,
    })
}

fn executable_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| {
        metadata.is_file() && metadata.permissions().mode() & ANY_EXECUTE_BITS != 0
    })
}

fn find_kill_binary() -> Option<PathBuf> {
    for candidate in [BIN_KILL, USR_BIN_KILL] {
        let path = Path::new(candidate);
        if executable_file(path) {
            return Some(path.to_path_buf());
        }
    }
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .filter(|directory| !directory.as_os_str().is_empty())
        .map(|directory| directory.join("kill"))
        .find(|candidate| executable_file(candidate))
}

pub fn kill_process_group(group: u32) -> Result<(), String> {
    assert!(group > 1, "a child process has pid above 1");
    let group_arg = group.to_string();
    let neg_group_arg = format!("-{group}");
    if let Some(kill_bin) = find_kill_binary() {
        let mut command = Command::new(kill_bin);
        command
            .env_clear()
            .args(["-KILL", "--", &neg_group_arg, &group_arg])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match command.status() {
            Ok(_) => return Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot kill process group: {error}")),
        }
    }
    let mut command = Command::new("bash");
    command
        .env_clear()
        .args([
            "-c",
            r#"builtin kill -KILL -- -"$1" "$1" 2>/dev/null || true"#,
            "_",
            &group_arg,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command
        .status()
        .map(|_| ())
        .map_err(|error| format!("cannot kill process group: {error}"))
}

fn output_read(output: &mut File, bytes_max: u64, kept_path: &Path) -> std::io::Result<String> {
    let length = output.metadata()?.len();
    if length <= bytes_max {
        let mut bytes = Vec::new();
        output.by_ref().take(bytes_max).read_to_end(&mut bytes)?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    let head_length = bytes_max / 2;
    let tail_length = bytes_max - head_length;
    let mut head = Vec::new();
    output.by_ref().take(head_length).read_to_end(&mut head)?;
    output.seek(SeekFrom::Start(length - tail_length))?;
    let mut tail = Vec::new();
    output.by_ref().take(tail_length).read_to_end(&mut tail)?;
    let mut kept = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(kept_path)?;
    output.seek(SeekFrom::Start(0))?;
    std::io::copy(&mut output.by_ref().take(length), &mut kept)?;
    Ok(format!(
        "{}\n[agent] {} bytes of output left out here: the limit is {bytes_max}; the whole output is in {}\n{}",
        String::from_utf8_lossy(&head),
        length - bytes_max,
        kept_path.display(),
        String::from_utf8_lossy(&tail)
    ))
}
