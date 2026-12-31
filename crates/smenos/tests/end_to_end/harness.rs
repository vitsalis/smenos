use super::*;
use std::io::Write;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;

pub(crate) const STATE_WAIT: Duration = Duration::from_secs(60);
pub(crate) const POLL_PAUSE: Duration = Duration::from_millis(10);
pub(crate) const PROBLEM: &str = "Find the smallest number.\n";
pub(crate) const BUILTIN_PROMPT: &str = include_str!("../../../agent/prompt.md");
pub(crate) const MINUTES: f64 = 1.0;
pub(crate) const BUDGET_DOLLARS: f64 = 10.0;
pub(crate) const JUDGE_TIME_LIMIT_SECONDS: u64 = 60;
pub(crate) const DEFAULT_MEMORY_BYTES: u64 = 67_108_864;
pub(crate) const END_FACT: &str = "- Every agent is stopped when the run ends. Every submission whose files `submit` has copied by then and that was not retracted is still judged.\n";
pub(crate) const JUDGE: &str = r#"n=$(cat answer); case "$n" in bad) echo '{"status":"invalid","feedback":"bad answer"}';; garbage) echo nonsense;; slow) sleep 100000;; where) echo "{\"status\":\"invalid\",\"feedback\":\"from $PACKAGE\"}";; gate) until [ -e "$PACKAGE/open" ]; do sleep 0.02; done; echo '{"status":"valid","score":1,"feedback":"ok"}';; hold\ *) set -f; set -- $n; touch "$PACKAGE/started-$2"; [ -d "$PACKAGE/public" ] && touch "$PACKAGE/public/started-$2"; until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done; echo "{\"status\":\"valid\",\"score\":$3,\"feedback\":\"ok\"}";; limit\ *) set -f; set -- $n; if [ -e "$PACKAGE/judge-limit" ]; then if [ -n "${3:-}" ]; then until [ -e "$PACKAGE/$3" ]; do sleep 0.02; done; fi; python3 -c 'import os,socket; p=os.environ["SMENOS_PROXY_SOCKET"]; os.chdir(os.path.dirname(p)); s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect("./"+os.path.basename(p)); s.sendall(b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"); s.recv(4096); s.close()'; cat "$PACKAGE/judge-limit" >&2; exit 3; fi; echo "{\"status\":\"valid\",\"score\":$2,\"feedback\":\"ok\"}";; fail) echo broken >&2; exit 7;; run) sub_id=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["submission_id"])'); echo "{\"status\":\"invalid\",\"feedback\":\"run $(dirname "$SMENOS_BATON") $sub_id\"}";; withdraw\ *) set -f; set -- $n; echo "{\"status\":\"valid\",\"score\":$2,\"feedback\":\"ok\",\"withdraws\":$3}";; refute\ *) set -f; set -- $n; echo "{\"status\":\"invalid\",\"feedback\":\"refuted\",\"withdraws\":$2}";; *) echo "{\"status\":\"valid\",\"score\":$n,\"feedback\":\"ok\"}";; esac"#;
pub(crate) const FRONTIER_JUDGE: &str = r#"line=$(cat answer); case "$line" in hold\ *) rest=${line#hold }; gate=${rest%% *}; payload=${rest#* }; touch "$PACKAGE/started-$gate"; [ -d "$PACKAGE/public" ] && touch "$PACKAGE/public/started-$gate"; until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done; printf '%s\n' "$payload";; *) printf '%s\n' "$line";; esac"#;
pub(crate) const SCRIPT_HEAD: &str = r#"#!/bin/sh
session=$2
cd "$session/work" || exit 9
await() { until "$@" >/dev/null 2>&1; do sleep 0.02; done; }
judged() { results | grep -q "^$1	"; }
has_inbox() { ls "$session"/inbox/*-"$1".md; }
take_inbox() { await has_inbox "$1"; cat "$session"/inbox/*-"$1".md > "$2"; }
idle() { while :; do sleep 1; done; }
case "$SMENOS_AGENT" in
"#;
const FATAL_EXIT1_TRAP: &str = "trap 'rc=$?; if [ \"$rc\" -eq 1 ] && [ -d \"$session\" ]; then printf '\\''{\"event\":\"end\",\"reason\":\"failed\",\"fatal\":true}\\n'\\'' >> \"$session/journal.jsonl\"; fi; exit \"$rc\"' EXIT\n";
const FATAL_EXIT1_WITH_TOOL_TRAP: &str = "trap 'rc=$?; if [ \"$rc\" -eq 1 ] && [ -d \"$session\" ]; then printf '\\''{\"event\":\"tool\",\"command\":\"true\",\"exit\":0}\\n{\"event\":\"end\",\"reason\":\"failed\",\"fatal\":true}\\n'\\'' >> \"$session/journal.jsonl\"; fi; exit \"$rc\"' EXIT\n";
const INOTIFY_WAIT_FN: &str = r#"run_wait() {
python3 - "$1" "$2" <<'PY'
import ctypes, json, os, select, subprocess, sys, time
mode, arg = sys.argv[1], sys.argv[2]
def check():
    if mode == "judged":
        out = subprocess.check_output(["results"], text=True)
        return any(line.startswith(arg + "\t") for line in out.splitlines())
    if mode == "inbox_contains":
        inbox = os.path.join(os.environ["SMENOS_SESSION"], "inbox")
        if not os.path.isdir(inbox):
            return False
        for name in os.listdir(inbox):
            p = os.path.join(inbox, name)
            try:
                if os.path.isfile(p):
                    with open(p, "r", encoding="utf-8", errors="replace") as fh:
                        if arg in fh.read():
                            return True
            except OSError:
                pass
        return False
    if mode == "inbox_suffix":
        inbox = os.path.join(os.environ["SMENOS_SESSION"], "inbox")
        if not os.path.isdir(inbox):
            return False
        return any(name.endswith(arg) for name in os.listdir(inbox))
    if mode == "baton_measure":
        try:
            bdir = os.environ.get("SMENOS_BATON", "/baton")
            with open(os.path.join(bdir, "record.json"), "r", encoding="utf-8") as fh:
                return float(json.load(fh)["measure"]) == float(arg)
        except Exception:
            return False
    raise ValueError(f"unknown wait mode: {mode}")
watch_dir = os.environ.get("SMENOS_BATON", "/baton") if mode == "baton_measure" else os.path.join(os.environ["SMENOS_SESSION"], "inbox")
if not check():
    deadline = time.monotonic() + 60.0
    if hasattr(select, "kqueue"):
        kq = select.kqueue()
        dir_fd = -1
        try:
            while not check():
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(f"timed out waiting for {mode} {arg!r}")
                if dir_fd < 0 and os.path.isdir(watch_dir):
                    dir_fd = os.open(watch_dir, os.O_RDONLY)
                    ev = select.kevent(
                        dir_fd,
                        filter=select.KQ_FILTER_VNODE,
                        flags=select.KQ_EV_ADD | select.KQ_EV_CLEAR,
                        fflags=(
                            select.KQ_NOTE_WRITE
                            | select.KQ_NOTE_EXTEND
                            | select.KQ_NOTE_RENAME
                            | select.KQ_NOTE_ATTRIB
                            | select.KQ_NOTE_DELETE
                        ),
                    )
                    kq.control([ev], 0, 0)
                    if check():
                        break
                kq.control([], 4, min(remaining, 0.05))
        finally:
            if dir_fd >= 0:
                os.close(dir_fd)
            kq.close()
    else:
        libc = ctypes.CDLL("libc.so.6", use_errno=True)
        libc.inotify_init.argtypes = []
        libc.inotify_init.restype = ctypes.c_int
        libc.inotify_add_watch.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_uint32]
        libc.inotify_add_watch.restype = ctypes.c_int
        fd = libc.inotify_init()
        if fd < 0:
            err = ctypes.get_errno()
            raise OSError(err, os.strerror(err), "inotify_init")
        try:
            wd = libc.inotify_add_watch(fd, watch_dir.encode(), 0x3CE)
            if wd < 0:
                err = ctypes.get_errno()
                raise OSError(err, os.strerror(err), watch_dir)
            while not check():
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(f"timed out waiting for {mode} {arg!r}")
                ready, _, _ = select.select([fd], [], [], remaining)
                if not ready:
                    raise TimeoutError(f"timed out waiting for {mode} {arg!r}")
                os.read(fd, 4096)
        finally:
            os.close(fd)
PY
}
"#;
pub(crate) const PY_UNIX_HTTP_CONN: &str = r#"class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, socket_path, timeout=30):
        super().__init__("localhost", timeout=timeout)
        self._socket_path = socket_path
    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._socket_path)
        self.sock = sock
"#;
pub(crate) const PY_UNIX_RAW: &str = r#"def unix_raw_bytes(payload, sock=None, timeout=5.0):
    import os
    sock = sock or os.environ.get("SMENOS_PROXY_SOCKET", "/run/smenos-proxy.sock")
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(timeout)
    s.connect(sock)
    try:
        s.sendall(payload)
    except OSError:
        pass
    chunks = []
    while True:
        try:
            data = s.recv(4096)
        except OSError:
            break
        if not data:
            break
        chunks.append(data)
    s.close()
    return b"".join(chunks)

def unix_raw(payload, sock=None, timeout=5.0):
    return unix_raw_bytes(payload, sock, timeout).decode("utf-8", "replace")
"#;
pub(crate) const MODEL_CALL: &str = r#"echo '{"event":"model","input_tokens":400000,"cached_input_tokens":200000,"output_tokens":100000}' >> "$session/journal.jsonl""#;

pub(crate) static DIRECTORIES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn metered_judge_py(
    stream: bool,
    fixed_score: Option<f64>,
    exit_on_402: bool,
) -> String {
    let score_stmt = match fixed_score {
        Some(score) => format!("val = {score:?}"),
        None => r#"val = float((pathlib.Path(os.environ["SMENOS_SUBMISSION"]) / "answer").read_text().strip())"#.to_owned(),
    };
    let body_dict = if stream {
        r#"{"model": "gpt-5-judge", "stream": True, "input": "grade"}"#
    } else {
        r#"{"model": "gpt-5-judge", "input": "grade this"}"#
    };
    let status_check = if exit_on_402 {
        "if b\"402\" in head:\n    sys.stderr.write(\"judge quota hit\\n\")\n    sys.exit(1)"
    } else {
        "assert b\"200 OK\" in head"
    };
    format!(
        r#"import json, os, pathlib, socket, sys
{PY_UNIX_RAW}
_inp = json.loads(sys.stdin.read())
{score_stmt}
body = json.dumps({body_dict}).encode("utf-8")
req = (
    b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n"
    + f"Content-Length: {{len(body)}}\r\nConnection: close\r\n\r\n".encode("ascii")
    + body
)
raw = unix_raw_bytes(req, os.environ["SMENOS_PROXY_SOCKET"], 30.0)
head = raw.split(b"\r\n", 1)[0]
{status_check}
print(json.dumps({{"status": "valid", "score": val, "feedback": "metered"}}))
"#
    )
}

pub(crate) fn restore_tree_permissions(root: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    let _ = std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700));
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            restore_tree_permissions(&entry.path());
        }
    }
}

pub(crate) struct TempDir(pub(crate) PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        restore_tree_permissions(&self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .canonicalize()
            .expect("the tests' directory")
            .join(format!(
                "{prefix}-{}-{}",
                std::process::id(),
                DIRECTORIES.fetch_add(1, Ordering::Relaxed)
            ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.0.join(rel)
    }
}

pub(crate) struct Swarm {
    pub(crate) root: PathBuf,
    pub(crate) run: PathBuf,
    pub(crate) package: PathBuf,
    pub(crate) config: Value,
    pub(crate) judge_concurrency_val: u32,
    pub(crate) test_agent_program: Option<PathBuf>,
    pub(crate) test_continue_wait_seconds: Option<String>,
    pub(crate) home_root: bool,
}

impl Drop for Swarm {
    fn drop(&mut self) {
        restore_tree_permissions(&self.root);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub(crate) fn pause_poll() {
    let (_tx, rx) = mpsc::channel::<()>();
    let _ = rx.recv_timeout(POLL_PAUSE);
}

fn poll_until(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + STATE_WAIT;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        pause_poll();
    }
}

pub(crate) fn wait_for(what: &str, condition: impl Fn() -> bool) {
    assert!(poll_until(condition), "timed out waiting for {what}");
}

pub(crate) fn swarm_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_smenos"));
    command.env(
        "SMENOS_CONFIG_DIR",
        Path::new(env!("CARGO_TARGET_TMPDIR"))
            .canonicalize()
            .expect("the tests' directory")
            .join("smenos-empty-default-config"),
    );
    command
}

pub(crate) fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

pub(crate) fn read_json(path: &Path) -> Value {
    serde_json::from_str(&read(path))
        .unwrap_or_else(|error| panic!("parse json {}: {error}", path.display()))
}

pub(crate) fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .unwrap_or_else(|error| panic!("mkdir {}: {error}", parent.display()));
    }
    std::fs::write(path, bytes).unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
}

pub(crate) fn write_json(path: &Path, value: &Value) {
    write_bytes(path, value.to_string().as_bytes());
}

pub(crate) fn mkfifo(path: &Path) {
    let status = Command::new("mkfifo")
        .arg(path)
        .status()
        .unwrap_or_else(|error| panic!("mkfifo {}: {error}", path.display()));
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

pub(crate) fn release_fifo_async(path: &Path) -> std::thread::JoinHandle<()> {
    let target = path.to_path_buf();
    std::thread::spawn(move || {
        if let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(&target) {
            let _ = file.write_all(b"go\n");
        }
    })
}

pub(crate) const HOST_SANDBOX: &str = if cfg!(target_os = "macos") {
    "seatbelt"
} else {
    "bwrap"
};

pub(crate) fn pid_exists(pid_str: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid_str}")).exists()
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("/bin/kill")
            .args(["-0", pid_str])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|st| st.success())
    }
}

pub(crate) fn bwrap_available() -> bool {
    Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--unshare-pid", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|st| st.success())
}

pub(crate) fn cpus() -> usize {
    std::thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(1)
}

pub(crate) fn exited(child: &mut Child) -> ExitStatus {
    let mut status = None;
    if !poll_until(|| {
        status = child.try_wait().expect("wait for swarm");
        status.is_some()
    }) {
        let _ = child.kill();
        let _ = child.wait();
        panic!("swarm did not end");
    }
    status.expect("swarm exit status")
}

pub(crate) fn finished(mut child: Child) -> Output {
    let stdout_handle = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            pipe.read_to_end(&mut buf).expect("read child stdout");
            buf
        })
    });
    let stderr_handle = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            pipe.read_to_end(&mut buf).expect("read child stderr");
            buf
        })
    });
    let status = exited(&mut child);
    let stdout = stdout_handle
        .map(|handle| handle.join().expect("join child stdout reader"))
        .unwrap_or_default();
    let stderr = stderr_handle
        .map(|handle| handle.join().expect("join child stderr reader"))
        .unwrap_or_default();
    Output {
        status,
        stdout,
        stderr,
    }
}

pub(crate) fn signal_pid(pid: u32, name: &str) {
    let status = Command::new("kill")
        .args(["-s", name, &pid.to_string()])
        .status()
        .expect("run kill");
    assert!(status.success());
}

pub(crate) fn signal(child: &Child, name: &str) {
    signal_pid(child.id(), name);
}

fn script_head_with_fatal_trap() -> String {
    let marker = "case \"$SMENOS_AGENT\" in\n";
    let prefix = SCRIPT_HEAD
        .strip_suffix(marker)
        .expect("SCRIPT_HEAD ends with case");
    format!("{prefix}{FATAL_EXIT1_TRAP}{marker}")
}

impl Swarm {
    fn allocate(agents_len: usize, program: Option<PathBuf>, home_root: bool) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .canonicalize()
            .expect("the tests' directory")
            .join(format!(
                "swarm-{}-{}",
                std::process::id(),
                DIRECTORIES.fetch_add(1, Ordering::Relaxed)
            ));
        let run = root.join("run");
        let package = root.join("package");
        for directory in [&run, &package] {
            std::fs::create_dir_all(directory).expect("create a directory");
        }
        std::fs::write(package.join("brief.md"), PROBLEM).expect("write the brief");
        let config = json!({
            "package": package,
            "agents": agents_len,
            "model": "model-under-test",
            "reasoning_effort": "high",
            "minutes": MINUTES,
            "budget_dollars": BUDGET_DOLLARS,
            "sandbox": "none",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "api_base": "https://model.invalid",
            "bash_timeout_seconds": 60,
        });
        let swarm = Self {
            root,
            run,
            package,
            config,
            judge_concurrency_val: 1,
            test_agent_program: program,
            test_continue_wait_seconds: Some("0".to_owned()),
            home_root,
        };
        swarm.add_api_key_account("openai", "openai-responses", "sk-test-default");
        swarm.judge(JUDGE_TIME_LIMIT_SECONDS, "lower")
    }

    pub(crate) fn new(agents: &[&str]) -> Self {
        let mut swarm = Self::allocate(agents.len(), None, false);
        let mut script = script_head_with_fatal_trap();
        for (index, body) in agents.iter().enumerate() {
            script.push_str(&format!("{})\n{body}\n;;\n", index + 1));
        }
        script.push_str("esac\n");
        let program = swarm.root.join("agent.sh");
        write_bytes(
            &program,
            script
                .replace("$ROOT", &swarm.root.display().to_string())
                .as_bytes(),
        );
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("make the agent executable");
        swarm.test_agent_program = Some(program);
        swarm
    }

    pub(crate) fn new_inotify(agents: &[&str], fatal_with_tool: bool) -> Self {
        let agents_len = if agents.is_empty() { 1 } else { agents.len() };
        let mut swarm = Self::allocate(agents_len, None, false)
            .with("minutes", json!(10.0))
            .with("budget_dollars", json!(50.0))
            .with("api_base", json!("http://127.0.0.1:9"));
        let program = swarm.write_inotify_script(agents, fatal_with_tool);
        swarm.test_agent_program = Some(program);
        swarm
    }

    pub(crate) fn bare() -> Self {
        Self::allocate(1, None, true)
            .with("minutes", json!(5.0))
            .with("api_base", json!("http://127.0.0.1:9"))
    }

    pub(crate) fn config_dir(&self) -> PathBuf {
        self.root.join("smenos-config")
    }

    pub(crate) fn write_inotify_script(&self, bodies: &[&str], fatal_with_tool: bool) -> PathBuf {
        let trap_line = if fatal_with_tool {
            FATAL_EXIT1_WITH_TOOL_TRAP
        } else {
            ""
        };
        let mut script = format!(
            "#!/bin/sh\n\
             session=$2\n\
             export SMENOS_SESSION=\"$session\"\n\
             cd \"$session/work\" || exit 9\n\
             {INOTIFY_WAIT_FN}\
             await_judged() {{ run_wait judged \"$1\"; }}\n\
             await_inbox() {{ run_wait inbox_contains \"$1\"; }}\n\
             await_baton_measure() {{ run_wait baton_measure \"$1\"; }}\n\
             sub_json() {{ printf '%s\\n' \"$2\" > \"$1\"; n=$(submit \"$1\"); await_judged \"$n\"; }}\n\
             idle() {{ f=\"$session/work/.idle.$$\"; mkfifo \"$f\" && exec 9<>\"$f\" && read _ <&9; }}\n\
             {trap_line}\
             case \"$SMENOS_AGENT\" in\n",
        );
        for (idx, body) in bodies.iter().enumerate() {
            script.push_str(&format!("{})\n{body}\n;;\n", idx + 1));
        }
        script.push_str("esac\n");
        let path = self.root.join("agent.sh");
        write_bytes(
            &path,
            script
                .replace("$ROOT", &self.root.display().to_string())
                .as_bytes(),
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod agent.sh");
        path
    }

    pub(crate) fn run_inotify_scripted(&self, bodies: &[&str], fatal_with_tool: bool) -> Output {
        let script = self.write_inotify_script(bodies, fatal_with_tool);
        self.base_command()
            .env("SMENOS_TEST_AGENT_PROGRAM", &script)
            .arg("run")
            .arg(&self.run)
            .stdin(Stdio::null())
            .output()
            .expect("run scripted smenos")
    }

    pub(crate) fn run_raw_scripted(&self, script_body: &str) -> Output {
        let script_path = self.root.join("custom_agent.sh");
        let full_script = format!(
            "#!/bin/sh\nsession=$2\ncd \"$session/work\" || exit 9\n{}\n",
            script_body.replace("$ROOT", &self.root.display().to_string())
        );
        write_bytes(&script_path, full_script.as_bytes());
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod custom_agent.sh");
        self.base_command()
            .env("SMENOS_TEST_AGENT_PROGRAM", &script_path)
            .arg("run")
            .arg(&self.run)
            .stdin(Stdio::null())
            .output()
            .expect("run smenos scripted")
    }

    pub(crate) fn run_builtin(&self) -> Output {
        self.base_command()
            .env_remove("SMENOS_TEST_AGENT_PROGRAM")
            .arg("run")
            .arg(&self.run)
            .stdin(Stdio::null())
            .output()
            .expect("run smenos builtin")
    }

    pub(crate) fn allow_restarts(self) -> Self {
        let program = self
            .test_agent_program
            .as_ref()
            .expect("allow_restarts requires scripted agent program");
        let current = read(program);
        let fatal_head = script_head_with_fatal_trap();
        let rest = current
            .strip_prefix(&fatal_head)
            .expect("agent script starts with fatal trap header");
        std::fs::write(program, format!("{SCRIPT_HEAD}{rest}"))
            .expect("rewrite agent script without fatal trap");
        self
    }

    pub(crate) fn add_account(&self, name: &str, contents: &str) -> PathBuf {
        let dir = self.config_dir().join("accounts").join(name);
        std::fs::create_dir_all(&dir).expect("create account directory");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod account dir");
        let path = dir.join("auth.json");
        std::fs::write(&path, contents).expect("write account auth.json");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod auth.json");
        path
    }

    pub(crate) fn add_api_key_account(&self, name: &str, provider: &str, api_key: &str) -> PathBuf {
        self.add_account(
            name,
            &json!({ "provider": provider, "api_key": api_key }).to_string(),
        )
    }

    pub(crate) fn with_continue_wait(mut self, seconds: Option<u64>) -> Self {
        self.test_continue_wait_seconds = seconds.map(|value| value.to_string());
        self
    }

    fn with_judge_manifest(self, objective: Value, command: &str, seconds: u64) -> Self {
        self.manifest_json(json!({
            "objective": objective,
            "judge": {
                "sandbox": "none",
                "command": command,
                "time_limit_seconds": seconds,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            },
        }))
    }

    pub(crate) fn judge(self, seconds: u64, direction: &str) -> Self {
        self.with_judge_manifest(
            json!({ "kind": "single-direction", "direction": direction }),
            JUDGE,
            seconds,
        )
    }

    pub(crate) fn judge_metrics(self, metrics: Value) -> Self {
        self.with_judge_manifest(
            json!({ "kind": "pareto-frontier", "metrics": metrics }),
            FRONTIER_JUDGE,
            JUDGE_TIME_LIMIT_SECONDS,
        )
    }

    pub(crate) fn judge_collection(self) -> Self {
        self.with_judge_manifest(
            json!({ "kind": "catalog" }),
            FRONTIER_JUDGE,
            JUDGE_TIME_LIMIT_SECONDS,
        )
    }

    pub(crate) fn manifest_json(self, mut value: Value) -> Self {
        if self.judge_concurrency_val != 1
            && let Some(judge_obj) = value.get_mut("judge").and_then(Value::as_object_mut)
            && !judge_obj.contains_key("concurrency")
        {
            judge_obj.insert("concurrency".to_owned(), json!(self.judge_concurrency_val));
        }
        std::fs::write(self.package.join("manifest.json"), value.to_string())
            .expect("write the manifest");
        self
    }

    pub(crate) fn judge_concurrency(mut self, concurrency: u32) -> Self {
        self.judge_concurrency_val = concurrency;
        let path = self.package.join("manifest.json");
        let mut manifest: Value = read_json(&path);
        manifest
            .get_mut("judge")
            .and_then(Value::as_object_mut)
            .expect("manifest judge object")
            .insert("concurrency".to_owned(), json!(concurrency));
        write_json(&path, &manifest);
        self
    }

    pub(crate) fn enable_judge_limit(self) -> Self {
        let pkg = self.package.clone();
        let (port, _seen) = spawn_concurrent_http_server(move |_req, _idx| {
            let limit_file = pkg.join("judge-limit");
            if let Ok(raw) = std::fs::read_to_string(&limit_file) {
                let last = raw
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("");
                let err_body = if last.is_empty() {
                    String::new()
                } else {
                    json!({"error": {"message": last}}).to_string()
                };
                (402, "application/json", err_body)
            } else {
                (200, "application/json", "{}".to_owned())
            }
        });
        self.with(
            "judge_model",
            json!({
                "model": "judge-limit-mock",
                "api_base": format!("http://127.0.0.1:{port}/v1"),
                "prices": { "input": 0.0, "cached_input": 0.0, "output": 0.0 },
            }),
        )
        .with("judge_budget_dollars", json!(10.0))
    }

    pub(crate) fn with(mut self, key: &str, value: Value) -> Self {
        if key == "sandbox" && (value == "bwrap" || value == "seatbelt" || value == "os") {
            std::fs::create_dir_all(self.package.join("public")).expect("create public dir");
        }
        self.config[key] = value;
        self
    }

    pub(crate) fn public_gate(&self, name: &str, contents: &str) {
        std::fs::write(self.package.join(name), contents).expect("write package gate");
        let pub_dir = self.package.join("public");
        if pub_dir.is_dir() {
            std::fs::write(pub_dir.join(name), contents).expect("write public gate");
        }
    }

    pub(crate) fn built_in_agent(mut self) -> Self {
        self.test_agent_program = None;
        self
    }

    pub(crate) fn starting_record(self, answer: &str) -> Self {
        std::fs::create_dir_all(self.package.join("baseline")).expect("create the baseline");
        std::fs::write(self.package.join("baseline/answer"), answer).expect("write the baseline");
        self
    }

    pub(crate) fn brief(&self, name: &str, text: &[u8]) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, text).expect("write a brief");
        path
    }

    pub(crate) fn base_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_smenos"));
        command.env("SMENOS_CONFIG_DIR", self.config_dir());
        if self.home_root {
            command.env("HOME", &self.root);
        }
        match &self.test_agent_program {
            Some(program) => {
                command.env("SMENOS_TEST_AGENT_PROGRAM", program);
            }
            None => {
                command.env_remove("SMENOS_TEST_AGENT_PROGRAM");
            }
        }
        match &self.test_continue_wait_seconds {
            Some(seconds) => {
                command.env("SMENOS_TEST_CONTINUE_WAIT_SECONDS", seconds);
            }
            None => {
                command.env_remove("SMENOS_TEST_CONTINUE_WAIT_SECONDS");
            }
        }
        command
    }

    pub(crate) fn command_on(&self, name: &str, target_run: &Path) -> Command {
        let mut command = self.base_command();
        command.arg(name).arg(target_run);
        command
    }

    pub(crate) fn command(&self, name: &str) -> Command {
        self.command_on(name, &self.run)
    }

    pub(crate) fn config_write(&self) {
        write_json(&self.run.join("config.json"), &self.config);
    }

    pub(crate) fn write_config(&self, value: &Value) {
        write_json(&self.run.join("config.json"), value);
    }

    pub(crate) fn start_existing(&self, name: &str) -> Child {
        self.command(name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start swarm")
    }

    pub(crate) fn start(&self, name: &str) -> Child {
        self.config_write();
        self.start_existing(name)
    }

    pub(crate) fn spawn(&self) -> Child {
        self.start("run")
    }

    pub(crate) fn last_end(&self) -> Value {
        let last = self.events().pop().expect("an event");
        assert_eq!(last["event"], "end", "the end is the last event");
        last
    }

    fn check_end_banner(&self, command: &str, reason: &str) -> Output {
        let output = finished(self.start(command));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("smenos: the run ended: {reason}\n"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    pub(crate) fn continued(&self, reason: &str) {
        let output = self.check_end_banner("continue", reason);
        assert!(output.status.success());
        assert_eq!(self.last_end()["reason"], reason);
    }

    pub(crate) fn drain_ended(&self, args: &[&str], reason: &str) {
        let output = self
            .command("drain")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run drain");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("smenos: the run ended: {reason}\n")
        );
        assert_eq!(self.last_end()["reason"], reason);
    }

    pub(crate) fn refuses(&self, name: &str, arguments: &[&str]) -> String {
        self.config_write();
        let output = self
            .command(name)
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .expect("run swarm");
        assert_eq!(output.status.code(), Some(1));
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    pub(crate) fn replace(&self, agent: u32) -> String {
        let output = self
            .command("replace")
            .arg(agent.to_string())
            .output()
            .expect("run replace");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("a line")
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.events()
            .iter()
            .map(|event| event["event"].as_str().expect("a name").to_owned())
            .collect()
    }

    pub(crate) fn agent_starts(&self) -> Vec<Value> {
        let mut starts: Vec<Value> = self
            .events_named("agent_start")
            .iter()
            .map(|event| json!([event["agent"], event["start"]]))
            .collect();
        starts.sort_by_key(|start| (start[0].as_u64(), start[1].as_u64()));
        starts
    }

    pub(crate) fn finish(&self) -> Output {
        finished(self.spawn())
    }

    pub(crate) fn ended(&self, reason: &str) {
        let output = self.check_end_banner("run", reason);
        assert!(output.status.success());
        assert_eq!(self.end()["reason"], reason);
    }

    pub(crate) fn ended_failed(&self, reason: &str) {
        let output = self.check_end_banner("run", reason);
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("all agents failed with 0 tool calls"),
            "{stderr}"
        );
        assert_eq!(self.end()["reason"], reason);
    }

    pub(crate) fn refused(&self) -> String {
        let output = self.finish();
        assert_eq!(output.status.code(), Some(1));
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    pub(crate) fn events(&self) -> Vec<Value> {
        let path = self.run.join("journal.jsonl");
        if !path.exists() {
            return Vec::new();
        }
        let text = read(&path);
        let complete = text.rfind('\n').map_or("", |end| &text[..end]);
        complete
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("a journal event"))
            .collect()
    }

    pub(crate) fn events_named(&self, name: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|event| event["event"] == name)
            .collect()
    }

    pub(crate) fn end(&self) -> Value {
        let ends = self.events_named("end");
        assert_eq!(ends.len(), 1, "one end event");
        assert_eq!(
            self.events().last().expect("an event")["event"],
            "end",
            "the end is the last event"
        );
        ends[0].clone()
    }

    pub(crate) fn wait_end(&self, reason: &str) {
        wait_for("the end of the run", || {
            if self.events_named("end").is_empty() || self.run.join("control.sock").exists() {
                return false;
            }
            let Ok(dir) = std::fs::File::open(&self.run) else {
                return false;
            };
            if dir.try_lock().is_ok() {
                let _ = dir.unlock();
                true
            } else {
                false
            }
        });
        assert_eq!(self.end()["reason"], reason);
    }

    pub(crate) fn result(&self, author: &str, number: u64) -> Value {
        let mut result = read_json(&self.run.join(format!("results/{author}/{number}.json")));
        result
            .as_object_mut()
            .expect("a result object")
            .remove("at")
            .expect("a time");
        result
    }

    pub(crate) fn work(&self, agent: u32, name: &str) -> PathBuf {
        self.run.join(format!("agents/{agent}/work/{name}"))
    }

    pub(crate) fn status(&self) -> String {
        let output = self.command("status").output().expect("run status");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("a text table")
    }

    pub(crate) fn status_json_on(&self, target_run: &Path) -> Value {
        let output = self
            .command_on("status", target_run)
            .arg("--json")
            .stdin(Stdio::null())
            .output()
            .expect("run status --json");
        assert!(
            output.status.success(),
            "status --json failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("parse status --json")
    }

    pub(crate) fn status_json(&self) -> Value {
        self.status_json_on(&self.run)
    }

    pub(crate) fn results_json(&self) -> Vec<Value> {
        let output = self
            .command("results")
            .arg("--json")
            .stdin(Stdio::null())
            .output()
            .expect("run results --json");
        assert!(
            output.status.success(),
            "results --json failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: Value = serde_json::from_slice(&output.stdout).expect("parse results --json");
        parsed.as_array().expect("results array").clone()
    }
}

pub(crate) fn valid_leg(
    number: u64,
    agent: Value,
    leg: Value,
    leg_number: Value,
    measure: f64,
) -> Value {
    json!({
        "number": number,
        "agent": agent,
        "leg": leg,
        "leg_number": leg_number,
        "files": ["answer"],
        "verdict": "valid",
        "measure": measure,
        "feedback": "ok",
    })
}

pub(crate) fn valid(number: u64, agent: Value, measure: f64) -> Value {
    let (leg, leg_number) = if agent.is_null() {
        (Value::Null, Value::Null)
    } else {
        (json!(1), json!(number))
    };
    valid_leg(number, agent, leg, leg_number, measure)
}

pub(crate) fn valid_withdrawing(
    number: u64,
    agent: Value,
    measure: f64,
    withdraws: &[u64],
) -> Value {
    let mut val = valid(number, agent, measure);
    val["withdraws"] = json!(withdraws);
    val
}

pub(crate) fn withdrawn(number: u64, agent: Value, measure: f64, withdrawn_by: u64) -> Value {
    let mut val = valid(number, agent, measure);
    val["withdrawn_by"] = json!(withdrawn_by);
    val
}

pub(crate) fn invalid_notes(result: &Value) -> &str {
    assert_eq!(result["verdict"], "invalid", "{result}");
    assert!(result.get("measure").is_none(), "{result}");
    result["feedback"].as_str().expect("feedback")
}

pub(crate) fn fault_notes(result: &Value, expected_fault: &str) -> String {
    assert_eq!(result["verdict"], "judge_fault", "{result}");
    assert_eq!(result["fault"], expected_fault, "{result}");
    assert!(result.get("measure").is_none(), "{result}");
    result["feedback"].as_str().expect("feedback").to_owned()
}

pub(crate) fn dir_file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
        .map(|entry| {
            entry
                .expect("a directory entry")
                .file_name()
                .into_string()
                .expect("a UTF-8 name")
        })
        .collect();
    names.sort();
    names
}

pub(crate) fn record_file_names(swarm: &Swarm) -> Vec<String> {
    dir_file_names(&swarm.run.join("record"))
}

pub(crate) fn exits(swarm: &Swarm) -> Vec<Value> {
    swarm
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["agent"], event["exit"], event["then"]]))
        .collect()
}

pub(crate) fn inbox_names(swarm: &Swarm, agent: u32) -> Vec<String> {
    dir_file_names(&swarm.run.join(format!("agents/{agent}/inbox")))
}

pub(crate) fn valid_metrics_leg(
    number: u64,
    agent: Value,
    leg: Value,
    leg_number: Value,
    metrics: Value,
    notes: &str,
) -> Value {
    json!({
        "number": number,
        "agent": agent,
        "leg": leg,
        "leg_number": leg_number,
        "files": ["answer"],
        "verdict": "valid",
        "metrics": metrics,
        "feedback": notes,
    })
}

pub(crate) fn valid_metrics(number: u64, agent: Value, metrics: Value, notes: &str) -> Value {
    let (leg, leg_number) = if agent.is_null() {
        (Value::Null, Value::Null)
    } else {
        (json!(1), json!(number))
    };
    valid_metrics_leg(number, agent, leg, leg_number, metrics, notes)
}

pub(crate) fn withdrawn_metrics(
    number: u64,
    agent: Value,
    metrics: Value,
    notes: &str,
    withdrawn_by: u64,
) -> Value {
    let mut val = valid_metrics(number, agent, metrics, notes);
    val["withdrawn_by"] = json!(withdrawn_by);
    val
}

pub(crate) fn with_short_socket_path<T>(socket_path: &Path, f: impl FnOnce(&Path) -> T) -> T {
    let parent = socket_path.parent().expect("socket parent");
    let name = socket_path
        .file_name()
        .and_then(|value| value.to_str())
        .expect("socket filename");
    let dir = std::fs::File::open(parent).expect("open socket parent");
    #[cfg(target_os = "linux")]
    let fd_dir = {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
    };
    #[cfg(target_os = "macos")]
    let fd_dir = {
        use std::os::unix::fs::MetadataExt;
        let meta = dir.metadata().expect("stat socket parent");
        PathBuf::from(format!("/.vol/{}/{}", meta.dev(), meta.ino()))
    };
    f(&fd_dir.join(name))
}

fn set_stream_timeouts_ok(stream: &UnixStream, dur: Duration) {
    if let Err(err) = stream.set_read_timeout(Some(dur))
        && !(cfg!(target_os = "macos") && err.raw_os_error() == Some(22))
    {
        panic!("set read timeout: {err}");
    }
    if let Err(err) = stream.set_write_timeout(Some(dur))
        && !(cfg!(target_os = "macos") && err.raw_os_error() == Some(22))
    {
        panic!("set write timeout: {err}");
    }
}

pub(crate) fn control_roundtrip(socket_path: &Path, payload: &[u8]) -> Value {
    use std::io::{BufRead, BufReader};
    let mut stream = with_short_socket_path(socket_path, |path| {
        UnixStream::connect(path).expect("connect to control.sock")
    });
    set_stream_timeouts_ok(&stream, Duration::from_secs(5));
    stream.write_all(payload).expect("write payload");
    stream.flush().expect("flush payload");
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .expect("read control reply");
    serde_json::from_str(&line)
        .unwrap_or_else(|error| panic!("invalid JSON reply {line:?}: {error}"))
}

pub(crate) fn send_raw_unix_http(socket: &Path, request: &[u8]) -> (String, String) {
    let mut stream = with_short_socket_path(socket, |path| {
        UnixStream::connect(path).expect("connect proxy unix socket")
    });
    set_stream_timeouts_ok(&stream, Duration::from_secs(10));
    let _ = stream.write_all(request);
    let _ = stream.shutdown(Shutdown::Write);
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read proxy response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").expect("HTTP head/body split");
    let status_line = head.lines().next().unwrap_or("").to_owned();
    (status_line, body.to_owned())
}
