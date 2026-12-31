use serde_json::Value;
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DRIVER_SRC: &str = concat!(
    "use std::path::Path;\n",
    "use std::process::ExitCode;\n",
    "fn main() -> ExitCode {\n",
    "    let session = std::env::args_os().nth(1).expect(\"session path\");\n",
    "    agent::run_session_cli(Path::new(&session))\n",
    "}\n",
);

pub enum Answer {
    Stream(Vec<Value>),
    RawStream(String),
    Json(Value),
    Status(u16, Value),
    Custom {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    CustomBytes {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    Stall(Vec<Value>),
    Hangup,
    Silence,
}

#[derive(Clone)]
pub struct Request {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub received_at: Instant,
}

impl Request {
    pub fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("the request has no {name} header"))
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("a JSON request body")
    }

    pub fn messages(&self) -> Vec<Value> {
        self.json()["messages"]
            .as_array()
            .expect("messages")
            .clone()
    }
}

pub struct Fake {
    pub base: String,
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Request>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Fake {
    pub fn start(answers: Vec<Answer>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let addr = listener.local_addr().expect("local address");
        let base = format!("http://{addr}");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&requests);
        let stop = Arc::clone(&shutdown);
        let handle = std::thread::spawn(move || {
            let mut answers = answers.into_iter();
            for stream in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let mut stream = stream.expect("accept");
                let request = request_read(&stream);
                seen.lock().expect("requests").push(request);
                let answer = answers.next().unwrap_or_else(|| {
                    Answer::Status(
                        599,
                        Value::String("the script has no further answer".into()),
                    )
                });
                answer_write(&mut stream, &answer, &stop);
            }
        });
        Self {
            base,
            addr,
            requests,
            shutdown,
            handle: Some(handle),
        }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("requests").clone()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn request_read(stream: &TcpStream) -> Request {
    let received_at = Instant::now();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("request line");
    let path = line.split(' ').nth(1).expect("a request path").to_owned();
    let mut headers = Vec::new();
    loop {
        line.clear();
        reader.read_line(&mut line).expect("header line");
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
    }
    let mut request = Request {
        path,
        headers,
        body: String::new(),
        received_at,
    };
    let length: usize = request
        .header("content-length")
        .parse()
        .expect("a content length");
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("request body");
    request.body = String::from_utf8(body).expect("a UTF-8 request body");
    request
}

fn wait_until_closed_or_stopped(stream: &mut TcpStream, stop: &AtomicBool) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let mut buf = [0_u8; 256];
    while !stop.load(Ordering::Acquire) {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
}

fn custom_response(status: u16, headers: &[(String, String)], body: &[u8]) -> Vec<u8> {
    let mut head = format!(
        "HTTP/1.1 {status} Scripted\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let mut raw = head.into_bytes();
    raw.extend_from_slice(body);
    raw
}

fn answer_write(stream: &mut TcpStream, answer: &Answer, stop: &AtomicBool) {
    let bytes: Vec<u8> = match answer {
        Answer::Hangup => return,
        Answer::Silence => {
            wait_until_closed_or_stopped(stream, stop);
            return;
        }
        Answer::Stream(events) | Answer::Stall(events) => {
            let mut text =
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                    .to_owned();
            for event in events {
                let name = event["type"].as_str().expect("an event type");
                text.push_str(&format!("event: {name}\ndata: {event}\n\n"));
            }
            text.into_bytes()
        }
        Answer::RawStream(body) => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        )
        .into_bytes(),
        Answer::Json(body) | Answer::Status(_, body) => {
            let status = match answer {
                Answer::Json(_) => 200,
                Answer::Status(status, _) => *status,
                _ => unreachable!(),
            };
            let body = body.to_string();
            format!(
                "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        }
        Answer::Custom {
            status,
            headers,
            body,
        } => custom_response(*status, headers, body.as_bytes()),
        Answer::CustomBytes {
            status,
            headers,
            body,
        } => custom_response(*status, headers, body),
    };
    stream.write_all(&bytes).expect("write the answer");
    if matches!(answer, Answer::Stall(_)) {
        wait_until_closed_or_stopped(stream, stop);
    }
}

fn collect_build_artifacts(
    dir: &Path,
    search_dirs: &mut BTreeSet<PathBuf>,
    agent_rlibs: &mut Vec<(SystemTime, PathBuf)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_build_artifacts(&path, search_dirs, agent_rlibs);
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let ext = path.extension().and_then(|ext| ext.to_str());
        if matches!(ext, Some("rlib" | "rmeta" | "so" | "dylib" | "a")) {
            search_dirs.insert(dir.to_path_buf());
            let is_agent_rlib = ext == Some("rlib")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name == "libagent.rlib" || name.starts_with("libagent-"));
            if is_agent_rlib {
                agent_rlibs.push((meta.modified().unwrap_or(UNIX_EPOCH), path));
            }
        }
    }
}

pub(crate) fn pid_is_alive(pid: &str) -> bool {
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        Path::new("/proc").join(pid).exists()
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("/bin/kill")
            .args(["-0", pid])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
}

fn prune_stale_driver_artifacts(tmp_root: &Path, out_dir: &Path, keep_bin: &Path) {
    if let Ok(entries) = std::fs::read_dir(tmp_root) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if let Some(pid) = name.strip_prefix("agent-cli-driver-")
                && !pid.is_empty()
                && pid.bytes().all(|b| b.is_ascii_digit())
                && !pid_is_alive(pid)
            {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(out_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path == keep_bin {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some((_, pid)) = name.rsplit_once(".tmp-")
                && pid_is_alive(pid)
            {
                continue;
            }
            if let Some(pid) = name
                .strip_prefix("driver-")
                .and_then(|rest| rest.strip_suffix(".rs"))
                && !pid_is_alive(pid)
            {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            if name.starts_with("smenos-agent-driver-") {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn driver_fingerprint(rlib: &Path, rustc: &std::ffi::OsStr) -> String {
    let rlib_hash = agent::sha256(&std::fs::read(rlib).expect("read libagent rlib"));
    let mut material = Vec::new();
    material.extend_from_slice(&rlib_hash);
    material.extend_from_slice(rlib.as_os_str().as_encoded_bytes());
    material.extend_from_slice(DRIVER_SRC.as_bytes());
    material.extend_from_slice(rustc.as_encoded_bytes());
    agent::sha256(&material)[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn agent_binary() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY
        .get_or_init(|| {
            let test_exe = std::env::current_exe().expect("current test executable");
            let profile_dir = test_exe
                .ancestors()
                .find(|dir| {
                    matches!(
                        dir.file_name().and_then(|name| name.to_str()),
                        Some("debug" | "release")
                    )
                })
                .expect("target profile directory");
            let profile_name = profile_dir
                .file_name()
                .and_then(|name| name.to_str())
                .expect("profile directory name");
            let mut search_dirs = BTreeSet::new();
            let mut agent_rlibs = Vec::new();
            collect_build_artifacts(profile_dir, &mut search_dirs, &mut agent_rlibs);
            agent_rlibs.sort_by(|left, right| right.cmp(left));
            assert!(
                !agent_rlibs.is_empty(),
                "no compiled libagent rlib found under {}",
                profile_dir.display()
            );
            let rlib = &agent_rlibs[0].1;
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            let tmp_root = Path::new(env!("CARGO_TARGET_TMPDIR"));
            let out_dir = tmp_root.join(format!("agent-cli-driver-{profile_name}"));
            std::fs::create_dir_all(&out_dir).expect("create agent driver directory");
            let tag = driver_fingerprint(rlib, &rustc);
            let bin_path = out_dir.join(format!("smenos-agent-driver-{tag}"));
            if !bin_path.is_file() {
                let pid = std::process::id();
                let src_path = out_dir.join(format!("driver-{pid}.rs"));
                let tmp_bin = out_dir.join(format!("smenos-agent-driver-{tag}.tmp-{pid}"));
                std::fs::write(&src_path, DRIVER_SRC).expect("write agent driver source");
                let mut cmd = Command::new(&rustc);
                cmd.arg("--edition")
                    .arg("2024")
                    .arg("--extern")
                    .arg(format!("agent={}", rlib.display()))
                    .arg("-o")
                    .arg(&tmp_bin)
                    .arg(&src_path);
                for dir in &search_dirs {
                    cmd.arg("-L").arg(format!("dependency={}", dir.display()));
                    cmd.arg("-L").arg(format!("native={}", dir.display()));
                }
                let output = cmd.output().expect("compile agent test driver with rustc");
                let _ = std::fs::remove_file(&src_path);
                if !output.status.success() || !tmp_bin.is_file() {
                    let _ = std::fs::remove_file(&tmp_bin);
                    panic!(
                        "rustc failed to link agent test driver against {}: {}",
                        rlib.display(),
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                std::fs::rename(&tmp_bin, &bin_path).expect("install compiled agent driver");
            }
            prune_stale_driver_artifacts(tmp_root, &out_dir, &bin_path);
            bin_path
        })
        .as_path()
}
