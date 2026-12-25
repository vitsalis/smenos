use serde_json::{Value, json};
use std::fmt::Display;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub const STATE_WAIT: Duration = Duration::from_secs(60);
pub const POLL_PAUSE: Duration = Duration::from_millis(10);
pub const PROBLEM: &str = "Minimize the objective value.\n";
pub const MINUTES: f64 = 10.0;
pub const BUDGET_DOLLARS: f64 = 50.0;
pub const JUDGE_TIME_LIMIT_SECONDS: u64 = 60;
pub const DEFAULT_MEMORY_BYTES: u64 = 67_108_864;

const JUDGE_DEFAULT: &str =
    r#"n=$(cat answer); echo "{\"valid\":true,\"measure\":$n,\"notes\":\"ok\"}""#;

const SCRIPT_HEAD: &str = r#"#!/bin/sh
session=$2
cd "$session/work" || exit 9
idle() { f="$session/work/.idle.$$"; mkfifo "$f" && exec 9<>"$f" && read _ <&9; }
case "$SMENOS_AGENT" in
"#;

static DIRECTORIES: AtomicU64 = AtomicU64::new(0);

pub fn next_temp_dir(prefix: &str) -> PathBuf {
    let base = must(
        Path::new("/var/tmp").canonicalize(),
        "canonicalize /var/tmp",
    );
    base.join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        DIRECTORIES.fetch_add(1, Ordering::Relaxed)
    ))
}

pub fn must<T, E: Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

pub fn pause_poll() {
    let (_tx, rx) = mpsc::channel::<()>();
    let _ = rx.recv_timeout(POLL_PAUSE);
}

pub fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + STATE_WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        pause_poll();
    }
}

pub fn read_text(path: &Path) -> String {
    must(
        std::fs::read_to_string(path),
        &format!("read {}", path.display()),
    )
}

pub fn mkfifo(path: &Path) {
    let status = must(
        Command::new("mkfifo").arg(path).status(),
        &format!("mkfifo {}", path.display()),
    );
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

pub fn release_fifo_async(path: &Path) -> std::thread::JoinHandle<()> {
    let target = path.to_path_buf();
    std::thread::spawn(move || {
        if let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(&target) {
            let _ = file.write_all(b"go\n");
            let _ = file.flush();
        }
    })
}

pub fn exited(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + STATE_WAIT;
    loop {
        if let Some(status) = must(child.try_wait(), "poll child") {
            return status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child did not exit within {STATE_WAIT:?}");
        }
        pause_poll();
    }
}

pub fn finished(mut child: Child) -> Output {
    exited(&mut child);
    must(child.wait_with_output(), "read child output")
}

pub fn send_signal(pid: u32, name: &str) {
    let status = must(
        Command::new("kill")
            .args(["-s", name, &pid.to_string()])
            .status(),
        "run kill",
    );
    assert!(status.success());
}

pub fn read_http_json_body(stream: &TcpStream) -> Option<Value> {
    let mut reader = BufReader::new(must(stream.try_clone(), "clone stream"));
    let mut content_len = 0_usize;
    loop {
        let mut line = String::new();
        if must(reader.read_line(&mut line), "read header") == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0_u8; content_len];
    if content_len > 0 {
        let _ = reader.read_exact(&mut body);
    }
    serde_json::from_slice::<Value>(&body).ok()
}

pub fn write_openai_sse_response(
    stream: &mut TcpStream,
    text: &str,
    input_tokens: u64,
    output_tokens: u64,
) {
    let payload = json!({
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}]
        }],
        "usage": {
            "input_tokens": input_tokens,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": output_tokens
        }
    });
    let sse = format!(
        "data: {}\n\n",
        json!({"type": "response.completed", "response": payload})
    );
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        sse.len(),
        sse
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

pub fn write_http_json_error(stream: &mut TcpStream, status_line: &str, err_body: Value) {
    let text = err_body.to_string();
    let resp = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        text.len(),
        text
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

pub struct Harness {
    pub root: PathBuf,
    pub run: PathBuf,
    pub package: PathBuf,
    pub config_dir: PathBuf,
    pub config: Value,
    pub test_agent_program: Option<PathBuf>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Harness {
    pub fn new(agents: &[&str]) -> Self {
        let root = next_temp_dir("steering-rel");
        let run = root.join("run");
        let package = root.join("package");
        let config_dir = root.join("smenos-config");
        let openai_account = config_dir.join("accounts/openai");
        for directory in [&run, &package, &openai_account] {
            must(std::fs::create_dir_all(directory), "create test directory");
        }
        must(
            std::fs::write(package.join("problem.md"), PROBLEM),
            "write problem.md",
        );
        must(
            std::fs::write(
                openai_account.join("auth.json"),
                r#"{"provider":"openai-responses","api_key":"sk-test-default"}"#,
            ),
            "write auth.json",
        );
        let mut script = SCRIPT_HEAD.to_owned();
        for (index, body) in agents.iter().enumerate() {
            script.push_str(&format!("{})\n{body}\n;;\n", index + 1));
        }
        script.push_str("esac\n");
        let program = root.join("agent.sh");
        must(
            std::fs::write(
                &program,
                script.replace("$ROOT", &root.display().to_string()),
            ),
            "write agent.sh",
        );
        must(
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)),
            "chmod agent.sh",
        );
        let judge_value = json!({
            "sandbox": "none",
            "command": JUDGE_DEFAULT,
            "objective": {
                "kind": "single-direction",
                "direction": "lower",
            },
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        });
        must(
            std::fs::write(package.join("judge.json"), judge_value.to_string()),
            "write judge.json",
        );
        let config = json!({
            "package": package,
            "agents": agents.len(),
            "model": "model-under-test",
            "reasoning_effort": "high",
            "minutes": MINUTES,
            "budget_dollars": BUDGET_DOLLARS,
            "sandbox": "none",
            "judge_concurrency": 1,
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "api_base": "http://127.0.0.1:9",
            "bash_timeout_seconds": 60,
        });
        Self {
            root,
            run,
            package,
            config_dir,
            config,
            test_agent_program: Some(program),
        }
    }

    pub fn add_account(&self, name: &str, provider: &str, key: &str) {
        let dir = self.config_dir.join("accounts").join(name);
        must(std::fs::create_dir_all(&dir), "mkdir account");
        must(
            std::fs::write(
                dir.join("auth.json"),
                json!({"provider": provider, "api_key": key}).to_string(),
            ),
            "write account auth.json",
        );
    }

    pub fn with(mut self, key: &str, value: Value) -> Self {
        self.config[key] = value;
        self
    }

    pub fn judge_json(self, value: Value) -> Self {
        must(
            std::fs::write(self.package.join("judge.json"), value.to_string()),
            "write judge.json",
        );
        self
    }

    pub fn config_write(&self) {
        must(
            std::fs::write(self.run.join("config.json"), self.config.to_string()),
            "write config.json",
        );
    }

    pub fn command_on(&self, subcommand: &str, target_run: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_smenos"));
        cmd.env("SMENOS_CONFIG_DIR", &self.config_dir)
            .env("SMENOS_TEST_CONTINUE_WAIT_SECONDS", "0");
        if let Some(program) = &self.test_agent_program {
            cmd.env("SMENOS_TEST_AGENT_PROGRAM", program);
        }
        cmd.arg(subcommand).arg(target_run);
        cmd
    }

    pub fn command(&self, subcommand: &str) -> Command {
        self.command_on(subcommand, &self.run)
    }

    pub fn spawn_subcommand(&self, subcommand: &str) -> Child {
        self.config_write();
        must(
            self.command(subcommand)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn(),
            "spawn smenos",
        )
    }

    pub fn spawn(&self) -> Child {
        self.spawn_subcommand("run")
    }

    pub fn events(&self) -> Vec<Value> {
        let path = self.run.join("journal.jsonl");
        if !path.exists() {
            return Vec::new();
        }
        let text = read_text(&path);
        let complete = text.rfind('\n').map_or("", |idx| &text[..idx]);
        complete
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| must(serde_json::from_str(line), "parse journal event"))
            .collect()
    }

    pub fn events_named(&self, name: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|ev| ev["event"] == name)
            .collect()
    }

    pub fn status_text_on(&self, target_run: &Path) -> String {
        let out = must(self.command_on("status", target_run).output(), "run status");
        assert!(
            out.status.success(),
            "status failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    pub fn status_json_on(&self, target_run: &Path) -> Value {
        let out = must(
            self.command_on("status", target_run).arg("--json").output(),
            "run status --json",
        );
        assert!(
            out.status.success(),
            "status --json failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        must(serde_json::from_slice(&out.stdout), "parse status --json")
    }

    pub fn result_json(&self, author: &str, number: u64) -> Value {
        let path = self
            .run
            .join("results")
            .join(author)
            .join(format!("{number}.json"));
        must(serde_json::from_str(&read_text(&path)), "parse result json")
    }
}
