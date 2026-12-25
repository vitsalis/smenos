use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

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
    Stall(Vec<Value>),
    RawStall(String),
    Hangup,
    Silence,
}

#[derive(Clone)]
pub struct Request {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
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
}

pub struct Fake {
    pub base: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Fake {
    pub fn start(answers: Vec<Answer>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let base = format!("http://{}", listener.local_addr().expect("local address"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            let mut answers = answers.into_iter();
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                let request = request_read(&stream);
                seen.lock().expect("requests").push(request);
                let answer = answers.next().unwrap_or_else(|| {
                    Answer::Status(
                        599,
                        Value::String("the script has no further answer".into()),
                    )
                });
                answer_write(&mut stream, &answer);
            }
        });
        Self { base, requests }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("requests").clone()
    }
}

fn request_read(stream: &TcpStream) -> Request {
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

fn answer_write(stream: &mut TcpStream, answer: &Answer) {
    let text = match answer {
        Answer::Hangup => return,
        Answer::Silence => {
            let _ = stream.read_to_end(&mut Vec::new());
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
            text
        }
        Answer::RawStream(body) | Answer::RawStall(body) => {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
            )
        }
        Answer::Json(body) => {
            let body = body.to_string();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        Answer::Status(status, body) => {
            let body = body.to_string();
            format!(
                "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        Answer::Custom {
            status,
            headers,
            body,
        } => {
            let mut head = format!(
                "HTTP/1.1 {status} Scripted\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (name, value) in headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            head.push_str("\r\n");
            head.push_str(body);
            head
        }
    };
    stream.write_all(text.as_bytes()).expect("write the answer");
    if matches!(answer, Answer::Stall(_) | Answer::RawStall(_)) {
        let _ = stream.read_to_end(&mut Vec::new());
    }
}

fn newest_source_mtime(path: &Path) -> SystemTime {
    let Ok(meta) = std::fs::metadata(path) else {
        return UNIX_EPOCH;
    };
    let mut newest = meta.modified().unwrap_or(UNIX_EPOCH);
    if meta.is_dir()
        && let Ok(entries) = std::fs::read_dir(path)
    {
        for entry in entries.flatten() {
            newest = newest.max(newest_source_mtime(&entry.path()));
        }
    }
    newest
}

pub fn smenos_binary() -> &'static Path {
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
            let target_dir = profile_dir.parent().expect("target directory");
            let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(Path::parent)
                .expect("workspace root");
            let source_mtime = [
                workspace_root.join("Cargo.toml"),
                workspace_root.join("Cargo.lock"),
                workspace_root.join("crates/agent/Cargo.toml"),
                workspace_root.join("crates/agent/src"),
                workspace_root.join("crates/smenos/Cargo.toml"),
                workspace_root.join("crates/smenos/src"),
            ]
            .iter()
            .map(|path| newest_source_mtime(path))
            .max()
            .unwrap_or(UNIX_EPOCH);
            let is_fresh = |candidate: &Path| {
                std::fs::metadata(candidate)
                    .ok()
                    .filter(|meta| meta.is_file())
                    .and_then(|meta| meta.modified().ok())
                    .is_some_and(|mtime| mtime >= source_mtime)
            };
            let shared_binary = profile_dir.join("smenos");
            if is_fresh(&shared_binary) {
                return shared_binary;
            }
            let isolated_target = target_dir.join("agent-test-bin");
            let isolated_binary = isolated_target.join(profile_name).join("smenos");
            if is_fresh(&isolated_binary) {
                return isolated_binary;
            }
            if let Some(cargo) = std::env::var_os("CARGO") {
                let mut build = Command::new(cargo);
                build
                    .current_dir(workspace_root)
                    .env("CARGO_TARGET_DIR", &isolated_target)
                    .args([
                        "build", "--quiet", "--locked", "-p", "smenos", "--bin", "smenos",
                    ]);
                if profile_name == "release" {
                    build.arg("--release");
                }
                let status = build
                    .status()
                    .expect("build smenos binary for agent end-to-end tests");
                assert!(status.success(), "cargo build -p smenos failed");
                assert!(
                    isolated_binary.is_file(),
                    "smenos binary missing at {}",
                    isolated_binary.display()
                );
                return isolated_binary;
            }
            assert!(
                shared_binary.is_file(),
                "smenos binary missing at {}",
                shared_binary.display()
            );
            shared_binary
        })
        .as_path()
}
