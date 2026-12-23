use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

pub enum Answer {
    Stream(Vec<Value>),
    RawStream(String),
    Status(u16, Value),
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
        Answer::Status(status, body) => {
            let body = body.to_string();
            format!(
                "HTTP/1.1 {status} Scripted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }
    };
    stream.write_all(text.as_bytes()).expect("write the answer");
    if matches!(answer, Answer::Stall(_) | Answer::RawStall(_)) {
        let _ = stream.read_to_end(&mut Vec::new());
    }
}
