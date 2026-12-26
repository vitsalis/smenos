use serde_json::Value;
use std::collections::BTreeSet;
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
    let bytes: Vec<u8> = match answer {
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
            text.into_bytes()
        }
        Answer::RawStream(body) => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
        )
        .into_bytes(),
        Answer::Json(body) => {
            let body = body.to_string();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        }
        Answer::Status(status, body) => {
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
            head.into_bytes()
        }
        Answer::CustomBytes {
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
            let mut raw = head.into_bytes();
            raw.extend_from_slice(body);
            raw
        }
    };
    stream.write_all(&bytes).expect("write the answer");
    if matches!(answer, Answer::Stall(_)) {
        let _ = stream.read_to_end(&mut Vec::new());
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
        if matches!(ext, Some("rlib" | "rmeta" | "so" | "a")) {
            if let Some(parent) = path.parent() {
                search_dirs.insert(parent.to_path_buf());
            }
            let is_agent_rlib = ext == Some("rlib")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("libagent"));
            if is_agent_rlib {
                agent_rlibs.push((meta.modified().unwrap_or(UNIX_EPOCH), path));
            }
        }
    }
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
                .or_else(|| test_exe.parent())
                .expect("target profile directory");
            let mut search_dirs = BTreeSet::new();
            let mut agent_rlibs = Vec::new();
            for sub in ["deps", "build"] {
                collect_build_artifacts(&profile_dir.join(sub), &mut search_dirs, &mut agent_rlibs);
            }
            collect_build_artifacts(profile_dir, &mut search_dirs, &mut agent_rlibs);
            agent_rlibs.sort_by(|left, right| right.cmp(left));
            assert!(
                !agent_rlibs.is_empty(),
                "no compiled libagent rlib found under {}",
                profile_dir.display()
            );
            let out_dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
                .join(format!("agent-cli-driver-{}", std::process::id()));
            std::fs::create_dir_all(&out_dir).expect("create agent driver directory");
            let src_path = out_dir.join("driver.rs");
            let bin_path = out_dir.join("smenos-agent-driver");
            std::fs::write(
                &src_path,
                concat!(
                    "use std::path::Path;\n",
                    "use std::process::ExitCode;\n",
                    "fn main() -> ExitCode {\n",
                    "    let args: Vec<String> = std::env::args().collect();\n",
                    "    match args.as_slice() {\n",
                    "        [_, cmd, sub, session] if cmd == \"agent\" && sub == \"run\" => {\n",
                    "            agent::run_session_cli(Path::new(session))\n",
                    "        }\n",
                    "        _ => {\n",
                    "            eprintln!(\"usage: smenos agent run <session>\");\n",
                    "            ExitCode::from(2)\n",
                    "        }\n",
                    "    }\n",
                    "}\n",
                ),
            )
            .expect("write agent driver source");
            let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
            let mut last_stderr = String::new();
            for (_, rlib) in &agent_rlibs {
                let mut cmd = Command::new(&rustc);
                cmd.arg("--edition")
                    .arg("2024")
                    .arg("--extern")
                    .arg(format!("agent={}", rlib.display()))
                    .arg("-o")
                    .arg(&bin_path)
                    .arg(&src_path);
                for dir in &search_dirs {
                    cmd.arg("-L").arg(format!("dependency={}", dir.display()));
                    cmd.arg("-L").arg(format!("native={}", dir.display()));
                }
                let output = cmd.output().expect("compile agent test driver with rustc");
                if output.status.success() && bin_path.is_file() {
                    return bin_path;
                }
                last_stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            }
            panic!("rustc failed to link agent test driver: {last_stderr}");
        })
        .as_path()
}
