use super::*;
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize},
};
use std::thread::JoinHandle;

#[derive(Clone)]
pub(crate) struct RecordedRequest {
    pub(crate) line: String,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: String,
}

pub(crate) fn http_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        404 => "Not Found",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

pub(crate) fn read_http_request(stream: &TcpStream) -> Option<RecordedRequest> {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return None;
    }
    let mut content_length: usize = 0;
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let lower = name.to_ascii_lowercase();
            let val = value.trim().to_owned();
            if lower == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(lower, val);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return None;
    }
    Some(RecordedRequest {
        line: request_line.trim().to_owned(),
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

pub(crate) fn read_http_json_body(stream: &TcpStream) -> Option<Value> {
    let req = read_http_request(stream)?;
    serde_json::from_str::<Value>(&req.body).ok()
}

pub(crate) fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) {
    let reason = http_reason(status);
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

pub(crate) struct MockHttpServer {
    pub(crate) port: u16,
    pub(crate) connections: Arc<AtomicUsize>,
    pub(crate) requests: Arc<Mutex<Vec<RecordedRequest>>>,
}

pub(crate) enum MockResponse {
    Sse(&'static str),
    Json(String),
    Redirect(String),
}

impl MockHttpServer {
    pub(crate) fn start(label: &'static str, stream_sse: bool) -> Self {
        let mode = if stream_sse {
            MockResponse::Sse(label)
        } else {
            MockResponse::Json(format!("{{\"server\":\"{label}\"}}"))
        };
        Self::start_with(mode)
    }

    pub(crate) fn start_with(mode: MockResponse) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let port = listener.local_addr().expect("mock server addr").port();
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let conn_count = Arc::clone(&connections);
        let seen = Arc::clone(&requests);
        let mode = Arc::new(mode);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                conn_count.fetch_add(1, Ordering::SeqCst);
                let seen = Arc::clone(&seen);
                let mode = Arc::clone(&mode);
                std::thread::spawn(move || {
                    let Some(req) = read_http_request(&stream) else {
                        return;
                    };
                    seen.lock().expect("lock requests").push(req);
                    match mode.as_ref() {
                        MockResponse::Sse(label) => {
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.flush();
                            let chunk1 = format!("data: {{\"server\":\"{label}\",\"part\":1}}\n\n");
                            let _ = stream.write_all(chunk1.as_bytes());
                            let _ = stream.flush();
                            let chunk2 = format!("data: {{\"server\":\"{label}\",\"part\":2}}\n\n");
                            let _ = stream.write_all(chunk2.as_bytes());
                            let _ = stream.flush();
                        }
                        MockResponse::Json(payload) => {
                            write_http_response(&mut stream, 200, "application/json", payload);
                        }
                        MockResponse::Redirect(location) => {
                            let response = format!(
                                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                });
            }
        });
        Self {
            port,
            connections,
            requests,
        }
    }

    pub(crate) fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    pub(crate) fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("lock requests").clone()
    }
}

pub(crate) struct MockReply {
    pub(crate) content_type: &'static str,
    pub(crate) body: String,
}

pub(crate) struct MockServer {
    pub(crate) base_url: String,
    pub(crate) requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
    thread: Option<JoinHandle<()>>,
}

impl MockServer {
    pub(crate) fn start(replies: Vec<MockReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("mock local_addr");
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&requests);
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
                let Some(req) = read_http_request(&stream) else {
                    continue;
                };
                seen_clone.lock().expect("lock seen").push(req);
                let reply = queue.lock().expect("lock queue").pop_front();
                match reply {
                    Some(reply) => {
                        write_http_response(&mut stream, 200, reply.content_type, &reply.body);
                    }
                    None => {
                        write_http_response(
                            &mut stream,
                            404,
                            "application/json",
                            r#"{"error":{"type":"not_found_error","message":"no more scripted replies"}}"#,
                        );
                    }
                }
                let _ = stream.shutdown(Shutdown::Both);
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            requests,
            stop,
            addr,
            thread: Some(thread),
        }
    }

    pub(crate) fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().expect("lock requests").clone()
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

fn serve_http_connection(
    mut stream: TcpStream,
    index: usize,
    seen: &Arc<Mutex<Vec<RecordedRequest>>>,
    handler: &(impl Fn(&RecordedRequest, usize) -> (u16, &'static str, String) + ?Sized),
) {
    let Some(req) = read_http_request(&stream) else {
        return;
    };
    seen.lock().expect("lock seen").push(req.clone());
    let (status, content_type, response_body) = handler(&req, index);
    write_http_response(&mut stream, status, content_type, &response_body);
}

pub(crate) fn spawn_http_server(
    handler: impl Fn(&RecordedRequest, usize) -> (u16, &'static str, String) + Send + 'static,
) -> (u16, Arc<Mutex<Vec<RecordedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http server");
    let port = listener.local_addr().expect("mock http addr").port();
    let seen = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let seen_bg = Arc::clone(&seen);
    std::thread::spawn(move || {
        for (index, stream) in listener.incoming().flatten().enumerate() {
            serve_http_connection(stream, index, &seen_bg, &handler);
        }
    });
    (port, seen)
}

pub(crate) fn spawn_concurrent_http_server(
    handler: impl Fn(&RecordedRequest, usize) -> (u16, &'static str, String) + Send + Sync + 'static,
) -> (u16, Arc<Mutex<Vec<RecordedRequest>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind concurrent mock http server");
    let port = listener.local_addr().expect("mock http addr").port();
    let seen = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let seen_bg = Arc::clone(&seen);
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for (index, stream) in listener.incoming().flatten().enumerate() {
            let seen_conn = Arc::clone(&seen_bg);
            let handler_conn = Arc::clone(&handler);
            std::thread::spawn(move || {
                serve_http_connection(stream, index, &seen_conn, handler_conn.as_ref());
            });
        }
    });
    (port, seen)
}

fn serve_model_connection(
    mut stream: TcpStream,
    index: usize,
    seen: &Arc<Mutex<Vec<Value>>>,
    handler: &(impl Fn(&Value, usize) -> (u16, &'static str, String) + ?Sized),
) {
    let Some(req) = read_http_request(&stream) else {
        return;
    };
    let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
    seen.lock().expect("lock seen").push(body.clone());
    let (status, content_type, response_body) = handler(&body, index);
    write_http_response(&mut stream, status, content_type, &response_body);
}

pub(crate) fn spawn_mock_model_server(
    handler: impl Fn(&Value, usize) -> (u16, &'static str, String) + Send + 'static,
) -> (u16, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock model server");
    let port = listener.local_addr().expect("mock model addr").port();
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_bg = Arc::clone(&seen);
    std::thread::spawn(move || {
        for (index, stream) in listener.incoming().flatten().enumerate() {
            serve_model_connection(stream, index, &seen_bg, &handler);
        }
    });
    (port, seen)
}

pub(crate) fn spawn_concurrent_mock_model_server(
    handler: impl Fn(&Value, usize) -> (u16, &'static str, String) + Send + Sync + 'static,
) -> (u16, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind concurrent mock model server");
    let port = listener.local_addr().expect("mock model addr").port();
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_bg = Arc::clone(&seen);
    let handler = Arc::new(handler);
    std::thread::spawn(move || {
        for (index, stream) in listener.incoming().flatten().enumerate() {
            let seen_conn = Arc::clone(&seen_bg);
            let handler_conn = Arc::clone(&handler);
            std::thread::spawn(move || {
                serve_model_connection(stream, index, &seen_conn, handler_conn.as_ref());
            });
        }
    });
    (port, seen)
}

pub(crate) fn openai_sse_bash_with_usage(
    call_id: &str,
    command: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> String {
    format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "id": format!("fc_{call_id}"),
                "call_id": call_id,
                "name": "bash",
                "arguments": json!({ "command": command }).to_string(),
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": input_tokens,
                    "input_tokens_details": { "cached_tokens": 0 },
                    "output_tokens": output_tokens,
                }
            }
        })
    )
}

pub(crate) fn openai_sse_message_with_usage(
    text: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> String {
    format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "message",
                "id": "msg_1",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": text }],
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": input_tokens,
                    "input_tokens_details": { "cached_tokens": 0 },
                    "output_tokens": output_tokens,
                }
            }
        })
    )
}

pub(crate) fn openai_sse_bash(call_id: &str, command: &str) -> String {
    openai_sse_bash_with_usage(call_id, command, 100, 10)
}

pub(crate) fn openai_sse_message(text: &str) -> String {
    openai_sse_message_with_usage(text, 100, 10)
}

pub(crate) fn write_openai_sse_response(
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
    write_http_response(stream, 200, "text/event-stream", &sse);
}

pub(crate) fn write_valid_openai_auth(swarm: &Swarm) {
    swarm.add_account(
        "openai",
        &json!({
            "access_token": "mock-token",
            "refresh_token": "mock-refresh",
            "client_id": "mock-client",
            "expires_at": 4102444800_u64,
        })
        .to_string(),
    );
}

pub(crate) fn configure_real_agent(swarm: Swarm, port: u16) -> Swarm {
    swarm
        .built_in_agent()
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
        .with("bash_timeout_seconds", json!(30))
        .with("context_window_tokens", json!(100000))
}

pub(crate) fn test_url_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        match bytes[idx] {
            b'+' => {
                out.push(b' ');
                idx += 1;
            }
            b'%' if idx + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[idx + 1..idx + 3]).expect("hex");
                out.push(u8::from_str_radix(hex, 16).expect("hex byte"));
                idx += 3;
            }
            byte => {
                out.push(byte);
                idx += 1;
            }
        }
    }
    String::from_utf8(out).expect("utf8 query value")
}

pub(crate) fn parse_query_params(url: &str) -> BTreeMap<String, String> {
    let (_, query) = url.split_once('?').expect("authorize query");
    let mut map = BTreeMap::new();
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').expect("query kv");
        map.insert(test_url_decode(k), test_url_decode(v));
    }
    map
}

pub(crate) fn test_base64url_nopad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    let mut idx = 0;
    while idx + 3 <= bytes.len() {
        let triple =
            ((bytes[idx] as u32) << 16) | ((bytes[idx + 1] as u32) << 8) | (bytes[idx + 2] as u32);
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(triple & 0x3f) as usize] as char);
        idx += 3;
    }
    let rem = bytes.len() - idx;
    if rem == 1 {
        let val = (bytes[idx] as u32) << 16;
        out.push(TABLE[((val >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((val >> 12) & 0x3f) as usize] as char);
    } else if rem == 2 {
        let val = ((bytes[idx] as u32) << 16) | ((bytes[idx + 1] as u32) << 8);
        out.push(TABLE[((val >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((val >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((val >> 6) & 0x3f) as usize] as char);
    }
    out
}

pub(crate) fn strip_jsonc_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    let mut in_string = false;
    let mut escaped = false;
    while index < bytes.len() {
        let ch = input[index..].chars().next().expect("valid utf8");
        let ch_len = ch.len_utf8();
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            index += ch_len;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            index += ch_len;
            continue;
        }
        if ch == '/' && index + 1 < bytes.len() && bytes[index + 1] == b'/' {
            index += 2;
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        }
        out.push(ch);
        index += ch_len;
    }
    out
}

pub(crate) fn extract_markdown_json_blocks(markdown: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let mut current_lang: Option<String> = None;
    let mut current_body = String::new();
    for line in markdown.lines() {
        let trimmed = line.trim();
        if let Some(lang) = &current_lang {
            if trimmed == "```" {
                blocks.push((lang.clone(), std::mem::take(&mut current_body)));
                current_lang = None;
            } else {
                current_body.push_str(line);
                current_body.push('\n');
            }
        } else if let Some(rest) = trimmed.strip_prefix("```") {
            let lang = rest.trim();
            if lang == "json" || lang == "jsonc" {
                current_lang = Some(lang.to_owned());
                current_body.clear();
            }
        }
    }
    assert!(current_lang.is_none(), "unclosed markdown code fence");
    blocks
}
