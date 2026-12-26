use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt::Display;
use std::fs::Permissions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

static SEQ: AtomicU64 = AtomicU64::new(0);
pub const WAIT_LIMIT: Duration = Duration::from_secs(60);

pub fn must<T, E: Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

pub fn some<T>(option: Option<T>, context: &str) -> T {
    match option {
        Some(value) => value,
        None => panic!("{context}"),
    }
}

pub struct TempWorkspace {
    pub root: PathBuf,
    pub run: PathBuf,
    pub package: PathBuf,
    pub config_dir: PathBuf,
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        restore_tree_permissions(&self.root);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn restore_tree_permissions(root: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    let _ = std::fs::set_permissions(root, Permissions::from_mode(0o700));
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            restore_tree_permissions(&entry.path());
        }
    }
}

impl TempWorkspace {
    pub fn new(label: &str) -> Self {
        let base = must(
            Path::new(env!("CARGO_TARGET_TMPDIR")).canonicalize(),
            "canonical target tmpdir",
        );
        let root = base.join(format!(
            "smenos-psm-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let run = root.join("run");
        let package = root.join("package");
        let config_dir = root.join("smenos-config");
        for dir in [&run, &package, &config_dir] {
            must(std::fs::create_dir_all(dir), "create workspace dir");
        }
        must(
            std::fs::write(package.join("brief.md"), "Find the smallest number.\n"),
            "write brief.md",
        );
        must(
            std::fs::write(
                package.join("manifest.json"),
                json!({
                    "objective": { "kind": "single-direction", "direction": "lower" },
                    "judge": {
                        "command": "n=$(cat answer); echo \"{\\\"status\\\":\\\"valid\\\",\\\"score\\\":$n,\\\"feedback\\\":\\\"ok\\\"}\"",
                        "sandbox": "none",
                        "time_limit_seconds": 30,
                        "memory_bytes": 67_108_864
                    }
                })
                .to_string(),
            ),
            "write manifest.json",
        );
        let ws = Self {
            root,
            run,
            package,
            config_dir,
        };
        ws.write_account("openai", "openai-responses", "sk-openai-secret-1");
        ws.write_account("anthropic", "anthropic", "sk-ant-secret-1");
        ws.write_account("openrouter", "openrouter", "sk-or-secret-1");
        ws
    }

    pub fn write_account(&self, account: &str, provider: &str, api_key: &str) {
        let dir = self.config_dir.join("accounts").join(account);
        must(std::fs::create_dir_all(&dir), "create account dir");
        must(
            std::fs::set_permissions(&dir, Permissions::from_mode(0o700)),
            "chmod 700",
        );
        let auth_path = dir.join("auth.json");
        must(
            std::fs::write(
                &auth_path,
                json!({
                    "provider": provider,
                    "api_key": api_key,
                })
                .to_string(),
            ),
            "write auth.json",
        );
        must(
            std::fs::set_permissions(&auth_path, Permissions::from_mode(0o600)),
            "chmod 600",
        );
    }

    pub fn write_config(&self, config: &Value) {
        must(
            std::fs::write(self.run.join("config.json"), config.to_string()),
            "write config",
        );
    }

    pub fn smenos_cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_smenos"));
        cmd.env("HOME", &self.root)
            .env("SMENOS_CONFIG_DIR", &self.config_dir)
            .env("SMENOS_TEST_CONTINUE_WAIT_SECONDS", "0")
            .env_remove("SMENOS_TEST_AGENT_PROGRAM");
        cmd
    }

    pub fn run_builtin(&self) -> Output {
        must(
            self.smenos_cmd().arg("run").arg(&self.run).output(),
            "run smenos builtin",
        )
    }

    pub fn run_scripted(&self, script_body: &str) -> Output {
        let script_path = self.root.join("custom_agent.sh");
        let full_script =
            format!("#!/bin/sh\nsession=$2\ncd \"$session/work\" || exit 9\n{script_body}\n");
        must(
            std::fs::write(&script_path, full_script),
            "write custom_agent.sh",
        );
        must(
            std::fs::set_permissions(&script_path, Permissions::from_mode(0o755)),
            "chmod custom_agent.sh",
        );
        must(
            self.smenos_cmd()
                .env("SMENOS_TEST_AGENT_PROGRAM", &script_path)
                .arg("run")
                .arg(&self.run)
                .output(),
            "run smenos scripted",
        )
    }

    pub fn status_json(&self) -> Value {
        let run_str = some(self.run.to_str(), "utf8 run");
        let out = must(
            self.smenos_cmd()
                .args(["status", run_str, "--json"])
                .output(),
            "run smenos status --json",
        );
        assert!(
            out.status.success(),
            "status failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        must(serde_json::from_slice(&out.stdout), "parse status json")
    }
}

pub struct MockReply {
    pub content_type: &'static str,
    pub body: String,
}

pub struct MockServer {
    pub base_url: String,
    pub seen_headers: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    addr: std::net::SocketAddr,
    thread: Option<JoinHandle<()>>,
}

pub fn read_http_request(stream: &TcpStream) -> (String, Vec<u8>) {
    let mut reader = BufReader::new(must(stream.try_clone(), "clone tcp stream"));
    let mut content_len: usize = 0;
    let mut raw_head = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        raw_head.push_str(&line);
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
    (raw_head, body)
}

impl MockServer {
    pub fn start(replies: Vec<MockReply>) -> Self {
        let listener = must(TcpListener::bind("127.0.0.1:0"), "bind mock server");
        let addr = must(listener.local_addr(), "mock local_addr");
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let seen_headers = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_headers);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_clone.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    break;
                };
                let (raw_head, _body) = read_http_request(&stream);
                if raw_head.is_empty() {
                    continue;
                }
                must(seen_clone.lock(), "lock seen").push(raw_head);
                let reply = must(queue.lock(), "lock queue").pop_front();
                let Some(reply) = reply else {
                    let body = r#"{"error":{"type":"not_found_error","message":"no more scripted replies"}}"#;
                    let resp = format!(
                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.content_type,
                    reply.body.len(),
                    reply.body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(Shutdown::Both);
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            seen_headers,
            stop,
            addr,
            thread: Some(thread),
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

pub fn bwrap_available() -> bool {
    let probe = Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--unshare-pid", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    probe.is_ok_and(|st| st.success())
}

pub fn send_raw_unix_http(socket: &Path, request: &[u8]) -> (String, String) {
    let mut stream = must(UnixStream::connect(socket), "connect proxy unix socket");
    must(
        stream.set_read_timeout(Some(Duration::from_secs(10))),
        "set read timeout",
    );
    let _ = stream.write_all(request);
    let _ = stream.shutdown(Shutdown::Write);
    let mut raw = Vec::new();
    must(stream.read_to_end(&mut raw), "read proxy response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = some(text.split_once("\r\n\r\n"), "HTTP head/body split");
    let status_line = head.lines().next().unwrap_or("").to_owned();
    (status_line, body.to_owned())
}
