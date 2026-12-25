use super::*;

pub(crate) const STATE_WAIT: Duration = Duration::from_secs(60);

pub(crate) const POLL_PAUSE: Duration = Duration::from_millis(10);

pub(crate) const TASK: &str = "Count the files.\n";

pub(crate) const PROMPT: &str = "You are a test agent.\n";

pub(crate) const RETRIES: u64 = 4;

pub(crate) const REFUSALS_MAX: u64 = 3;

pub(crate) const MODEL_CALL_SECONDS_MAX: u64 = 60;

pub(crate) const LOGIN_LIFETIME_SECONDS: u64 = 3600;

pub(crate) const USAGE_LIMIT_STATUS: i32 = 3;

pub(crate) const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";

pub(crate) const USAGE_LIMIT_MESSAGE: &str = "The ChatGPT user has reached their Subscription Sharing usage limit. Ask the user to try again after their usage limit resets or use an API key instead.";

pub(crate) const LOCKED_STATUS: i32 = 4;

pub(crate) const REFUSING_API_BASE: &str = "http://127.0.0.1:1";

pub(crate) const KILLS_WHILE_JOURNALING: usize = 20;

pub(crate) const WINDOW_TOKENS: u64 = 4000;

pub(crate) const NEAR_WINDOW_INPUT_TOKENS: u64 = 3990;

pub(crate) const OVER_WINDOW_INPUT_TOKENS: u64 = 4001;

pub(crate) const OVERFLOWING_OUTPUT_TOKENS: u64 = 20;

pub(crate) const REFUSED_MESSAGE: &str = "This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request. Otherwise, confirm that the access_programs.cyber parameter is set to the appropriate tier, and note that some cybersecurity requests are still limited, even when Daybreak is on.";

pub(crate) const REFUSED_EVENT: &str = r#"{"type":"error","sequence_number":3,"error":{"message":"This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request. Otherwise, confirm that the access_programs.cyber parameter is set to the appropriate tier, and note that some cybersecurity requests are still limited, even when Daybreak is on.","type":"invalid_request","param":null,"code":"cyber_policy"}}"#;

pub(crate) const WAITING_COMMAND: &str =
    "echo $$ > started; until [ -e release ]; do sleep 0.05; done";

pub(crate) static DIRECTORIES: AtomicU64 = AtomicU64::new(0);

pub(crate) struct Run {
    pub(crate) root: PathBuf,
    pub(crate) session: PathBuf,
    pub(crate) workdir: PathBuf,
    pub(crate) fake: Fake,
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub(crate) fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_secs()
}

fn poll_until(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(POLL_PAUSE);
    }
}

pub(crate) fn wait_for(what: &str, condition: impl Fn() -> bool) {
    assert!(
        poll_until(STATE_WAIT, condition),
        "timed out waiting for {what}"
    );
}

pub(crate) fn user(text: &str) -> Value {
    json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] })
}

pub(crate) fn call_arguments(call_id: &str, arguments: Value) -> Value {
    json!({
        "type": "function_call",
        "id": format!("fc_{call_id}"),
        "call_id": call_id,
        "name": "bash",
        "arguments": arguments.to_string(),
    })
}

pub(crate) fn call(call_id: &str, command: &str) -> Value {
    call_arguments(call_id, json!({ "command": command }))
}

pub(crate) fn sent(mut item: Value) -> Value {
    item.as_object_mut().expect("an item object").remove("id");
    item
}

pub(crate) fn message(text: &str) -> Value {
    json!({
        "type": "message",
        "id": "msg_1",
        "role": "assistant",
        "content": [{ "type": "output_text", "text": text }],
    })
}

pub(crate) fn stream(items: &[Value]) -> Answer {
    let mut events: Vec<Value> = items
        .iter()
        .map(|item| json!({ "type": "response.output_item.done", "item": item }))
        .collect();
    events.push(json!({
        "type": "response.completed",
        "response": { "usage": usage() },
    }));
    Answer::Stream(events)
}

pub(crate) fn usage() -> Value {
    json!({
        "input_tokens": 100,
        "input_tokens_details": { "cached_tokens": 40 },
        "output_tokens": 10,
    })
}

pub(crate) fn text(item: &Value) -> &str {
    item["content"][0]["text"].as_str().expect("a message text")
}

pub(crate) fn output(item: &Value) -> &str {
    assert_eq!(item["type"], "function_call_output");
    item["output"].as_str().expect("an output text")
}

impl Run {
    pub(crate) fn start(answers: Vec<Answer>) -> Self {
        Self::start_with(answers, LOGIN_LIFETIME_SECONDS, MODEL_CALL_SECONDS_MAX)
    }

    pub(crate) fn start_expiring(answers: Vec<Answer>, login_seconds: u64) -> Self {
        Self::start_with(answers, login_seconds, MODEL_CALL_SECONDS_MAX)
    }

    pub(crate) fn start_with(
        answers: Vec<Answer>,
        login_seconds: u64,
        model_call_seconds_max: u64,
    ) -> Self {
        let root = std::env::temp_dir().join(format!(
            "smenos-agent-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
        let session = root.join("session");
        let workdir = root.join("work");
        for directory in [&session, &workdir, &root.join("home")] {
            std::fs::create_dir_all(directory).expect("create a directory");
        }
        let fake = Fake::start(answers);
        std::fs::write(session.join("prompt.md"), PROMPT).expect("write the prompt");
        std::fs::write(session.join("task.md"), TASK).expect("write the task");
        let config = json!({
            "model": "model-under-test",
            "reasoning_effort": "high",
            "workdir": workdir,
            "api_base": fake.base,
            "auth_file": "../auth.json",
            "bash_timeout_seconds": 30,
            "bash_timeout_seconds_max": 60,
            "bash_output_bytes_max": 64,
            "context_window_tokens": WINDOW_TOKENS,
            "model_call_seconds_max": model_call_seconds_max,
            "retries": RETRIES,
            "retry_wait_seconds": 0,
            "refusals_max": REFUSALS_MAX,
        });
        std::fs::write(session.join("config.json"), config.to_string()).expect("write the config");
        let login = json!({
            "access_token": "access-current",
            "refresh_token": "refresh-current",
            "client_id": "client-1",
            "auth_base": fake.base,
            "expires_at": unix_seconds() + login_seconds,
        });
        std::fs::write(root.join("auth.json"), login.to_string()).expect("write the login");
        Self {
            root,
            session,
            workdir,
            fake,
        }
    }

    pub(crate) fn config_set(&self, key: &str, value: Value) {
        let path = self.session.join("config.json");
        let mut config: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read the config"))
                .expect("a JSON config");
        config[key] = value;
        std::fs::write(&path, config.to_string()).expect("write the config");
    }

    pub(crate) fn config_remove(&self, key: &str) {
        let path = self.session.join("config.json");
        let mut config: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read the config"))
                .expect("a JSON config");
        if let Some(fields) = config.as_object_mut() {
            fields.remove(key);
        }
        std::fs::write(&path, config.to_string()).expect("write the config");
    }

    pub(crate) fn use_proxy_socket(&self, socket: impl Into<Value>) {
        self.config_remove("auth_file");
        self.config_set("proxy_socket", socket.into());
    }

    pub(crate) fn agent(&self) -> Command {
        let mut command = Command::new(agent_binary());
        command
            .arg("agent")
            .arg("run")
            .arg(&self.session)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").expect("a PATH"))
            .env("HOME", self.root.join("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    pub(crate) fn run(&self) -> Output {
        self.agent().output().expect("run the agent")
    }

    pub(crate) fn run_to_reply(&self) {
        let output = self.run();
        assert!(
            output.status.success(),
            "the agent failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    pub(crate) fn inputs(&self) -> Vec<Vec<Value>> {
        self.fake
            .requests()
            .iter()
            .filter(|request| request.path == "/responses")
            .map(|request| {
                request.json()["input"]
                    .as_array()
                    .expect("an input")
                    .clone()
            })
            .collect()
    }

    pub(crate) fn journal(&self) -> Vec<Value> {
        std::fs::read_to_string(self.session.join("journal.jsonl"))
            .expect("read the journal")
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON journal line"))
            .collect()
    }

    pub(crate) fn events(&self) -> Vec<String> {
        self.journal()
            .iter()
            .map(|line| line["event"].as_str().expect("an event name").to_owned())
            .collect()
    }

    pub(crate) fn transcript(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.session.join("transcript.json"))
            .expect("read the transcript");
        serde_json::from_str::<Value>(&text).expect("a JSON transcript")["items"]
            .as_array()
            .expect("the items")
            .clone()
    }

    pub(crate) fn result(&self) -> String {
        std::fs::read_to_string(self.session.join("result.md")).expect("read the result")
    }

    pub(crate) fn wait_for_started(&self) -> PathBuf {
        let started = self.workdir.join("started");
        wait_for("the command to start", || {
            std::fs::read_to_string(&started).is_ok_and(|pid| pid.ends_with('\n'))
        });
        let pid = std::fs::read_to_string(&started).expect("read the pid");
        Path::new("/proc").join(pid.trim())
    }

    pub(crate) fn release(&self, process: &Path) {
        std::fs::write(self.workdir.join("release"), "").expect("release the command");
        wait_for("the command to end", || !process.exists());
    }
}

pub(crate) fn bwrap_agent(run: &Run) -> Command {
    let mut bwrap = Command::new("bwrap");
    bwrap
        .args([
            "--dev-bind",
            "/",
            "/",
            "--unshare-pid",
            "--die-with-parent",
            "--proc",
            "/proc",
            "--",
        ])
        .arg(agent_binary())
        .arg("agent")
        .arg("run")
        .arg(&run.session)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("a PATH"))
        .env("HOME", run.root.join("home"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bwrap
}

pub(crate) fn wait_for_exit(command: &mut Command, limit: Duration) -> Output {
    let mut child = command.spawn().expect("start the process");
    if !poll_until(limit, || {
        child.try_wait().expect("poll the process").is_some()
    }) {
        let _ = child.kill();
        let _ = child.wait();
        panic!("process did not exit within {limit:?}");
    }
    child.wait_with_output().expect("read process output")
}

pub(crate) fn reasoning() -> Value {
    json!({
        "type": "reasoning",
        "id": "rs_1",
        "summary": [],
        "encrypted_content": "sealed",
    })
}

pub(crate) fn refused_in_stream() -> Value {
    serde_json::from_str(REFUSED_EVENT).expect("the recorded event")
}

pub(crate) fn half_stalled() -> Answer {
    Answer::Stall(vec![
        json!({ "type": "response.output_item.done", "item": message("Half") }),
    ])
}

pub(crate) fn half() -> Answer {
    Answer::Stream(vec![
        json!({ "type": "response.output_item.done", "item": message("Half") }),
    ])
}

pub(crate) fn cut_off(items: &[Value], details: &Value) -> Answer {
    let mut events: Vec<Value> = items
        .iter()
        .map(|item| json!({ "type": "response.output_item.done", "item": item }))
        .collect();
    events.push(json!({
        "type": "response.incomplete",
        "response": { "status": "incomplete", "incomplete_details": details, "usage": usage() },
    }));
    Answer::Stream(events)
}

pub(crate) fn trace(output: &Output) -> Vec<Value> {
    let printed = String::from_utf8(output.stdout.clone()).expect("UTF-8 standard output");
    assert!(printed.is_empty() || printed.ends_with('\n'));
    printed
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON trace line"))
        .collect()
}

pub(crate) fn traced_inputs(lines: &[Value]) -> Vec<Vec<Value>> {
    let mut inputs: Vec<Vec<Value>> = Vec::new();
    for line in lines {
        let mut input = match (line["afresh"].as_bool(), inputs.last()) {
            (Some(false), Some(previous)) => previous.clone(),
            (Some(true), _) => Vec::new(),
            _ => panic!("a trace line continues no input: {line}"),
        };
        input.extend(line["input"].as_array().expect("an input").iter().cloned());
        inputs.push(input);
    }
    inputs
}

pub(crate) fn stream_using(items: &[Value], input_tokens: u64, output_tokens: u64) -> Answer {
    let mut events: Vec<Value> = items
        .iter()
        .map(|item| json!({ "type": "response.output_item.done", "item": item }))
        .collect();
    events.push(json!({
        "type": "response.completed",
        "response": { "usage": {
            "input_tokens": input_tokens,
            "input_tokens_details": { "cached_tokens": 0 },
            "output_tokens": output_tokens,
        } },
    }));
    Answer::Stream(events)
}

pub(crate) fn overflowing(items: &[Value]) -> Answer {
    stream_using(items, NEAR_WINDOW_INPUT_TOKENS, OVERFLOWING_OUTPUT_TOKENS)
}

pub(crate) fn kept_transcript_path(run: &Run, turn: u64) -> PathBuf {
    run.session
        .canonicalize()
        .expect("resolve the session")
        .join(format!("transcripts/{turn}.json"))
}

pub(crate) fn kept_transcript(run: &Run, turn: u64) -> Vec<Value> {
    let text =
        std::fs::read_to_string(kept_transcript_path(run, turn)).expect("read a kept transcript");
    serde_json::from_str::<Value>(&text).expect("a JSON transcript")["items"]
        .as_array()
        .expect("the items")
        .clone()
}

pub(crate) fn kept_transcripts(run: &Run) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(run.session.join("transcripts"))
        .expect("list the kept transcripts")
        .map(|entry| {
            entry
                .expect("a kept transcript")
                .file_name()
                .into_string()
                .expect("a UTF-8 name")
        })
        .collect();
    names.sort();
    names
}

pub(crate) fn started_again(run: &Run, turn: u64) -> Value {
    user(&format!(
        "[agent] the context was {} tokens, over the window of {WINDOW_TOKENS}: the transcript was started again from the task. The transcript until then is the file {}. Files are untouched.",
        NEAR_WINDOW_INPUT_TOKENS + OVERFLOWING_OUTPUT_TOKENS,
        kept_transcript_path(run, turn).display()
    ))
}

pub(crate) fn anthropic_user(text: &str) -> Value {
    json!({ "role": "user", "content": [{ "type": "text", "text": text }] })
}

pub(crate) fn anthropic_stream(events: Vec<Value>) -> Answer {
    Answer::Stream(events)
}

pub(crate) fn anthropic_reply_events(
    blocks: &[Value],
    stop_reason: &str,
    uncached_input: u64,
    cache_creation: u64,
    cache_read: u64,
    output: u64,
) -> Vec<Value> {
    let mut events = vec![json!({
        "type": "message_start",
        "message": {
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [],
            "model": "claude-opus-5-5",
            "stop_reason": null,
            "usage": {
                "input_tokens": uncached_input,
                "cache_creation_input_tokens": cache_creation,
                "cache_read_input_tokens": cache_read,
                "output_tokens": 1,
            },
        },
    })];
    for (index, block) in blocks.iter().enumerate() {
        match block["type"].as_str().expect("block type") {
            "thinking" => {
                events.push(json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": { "type": "thinking", "thinking": "", "signature": "" },
                }));
                let thinking = block["thinking"].as_str().unwrap_or_default();
                if !thinking.is_empty() {
                    events.push(json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": { "type": "thinking_delta", "thinking": thinking },
                    }));
                }
                let signature = block["signature"].as_str().unwrap_or_default();
                if !signature.is_empty() {
                    events.push(json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": { "type": "signature_delta", "signature": signature },
                    }));
                }
                events.push(json!({ "type": "content_block_stop", "index": index }));
            }
            "text" => {
                events.push(json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": { "type": "text", "text": "" },
                }));
                let text = block["text"].as_str().unwrap_or_default();
                if !text.is_empty() {
                    events.push(json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": { "type": "text_delta", "text": text },
                    }));
                }
                events.push(json!({ "type": "content_block_stop", "index": index }));
            }
            "tool_use" => {
                events.push(json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {
                        "type": "tool_use",
                        "id": block["id"],
                        "name": block["name"],
                        "input": {},
                    },
                }));
                let serialized = block["input"].to_string();
                let split = serialized.len() / 2;
                events.push(json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": { "type": "input_json_delta", "partial_json": &serialized[..split] },
                }));
                events.push(json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": { "type": "input_json_delta", "partial_json": &serialized[split..] },
                }));
                events.push(json!({ "type": "content_block_stop", "index": index }));
            }
            _ => {
                events.push(json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": block,
                }));
                events.push(json!({ "type": "content_block_stop", "index": index }));
            }
        }
    }
    events.push(json!({ "type": "ping" }));
    events.push(json!({
        "type": "message_delta",
        "delta": { "stop_reason": stop_reason, "stop_sequence": null },
        "usage": { "output_tokens": output },
    }));
    events.push(json!({ "type": "message_stop" }));
    events
}

pub(crate) fn start_anthropic(answers: Vec<Answer>, login: Value) -> Run {
    let run = Run::start(answers);
    let path = run.session.join("config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).expect("read the config"))
        .expect("a JSON config");
    config["provider"] = json!("anthropic");
    config["model"] = json!("claude-opus-5-5");
    config["max_output_tokens"] = json!(16384);
    std::fs::write(&path, config.to_string()).expect("write the config");
    std::fs::write(run.root.join("auth.json"), login.to_string()).expect("write anthropic login");
    run
}

pub(crate) fn openrouter_user(text: &str) -> Value {
    json!({ "role": "user", "content": text })
}

pub(crate) fn openrouter_sse(chunks: &[Value], comments: &[&str], done: bool) -> String {
    let mut text = String::new();
    for comment in comments {
        text.push_str(&format!(": {comment}\n\n"));
    }
    for (index, chunk) in chunks.iter().enumerate() {
        if index == 1 {
            text.push_str(": OPENROUTER PROCESSING\n\n");
        }
        text.push_str(&format!("data: {chunk}\n\n"));
    }
    if done {
        text.push_str("data: [DONE]\n\n");
    }
    text
}

pub(crate) fn openrouter_text_reply(
    text: &str,
    prompt_tokens: u64,
    cached_tokens: Option<u64>,
    completion_tokens: u64,
) -> Answer {
    let usage = match cached_tokens {
        Some(cached) => json!({
            "prompt_tokens": prompt_tokens,
            "prompt_tokens_details": { "cached_tokens": cached },
            "completion_tokens": completion_tokens,
        }),
        None => json!({
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
        }),
    };
    Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": { "role": "assistant", "content": text }, "finish_reason": null }],
            }),
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            }),
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [],
                "usage": usage,
            }),
        ],
        &["OPENROUTER PROCESSING"],
        true,
    ))
}

pub(crate) fn start_openrouter(answers: Vec<Answer>, login: Value) -> Run {
    let run = Run::start(answers);
    let path = run.session.join("config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).expect("read the config"))
        .expect("a JSON config");
    config["provider"] = json!("openrouter");
    config["model"] = json!("deepseek/deepseek-v1.4-flash-1017");
    std::fs::write(&path, config.to_string()).expect("write the config");
    std::fs::write(run.root.join("auth.json"), login.to_string()).expect("write openrouter login");
    run
}

pub(crate) const ROLLBACK_OUTPUT_STUB: &str = "[agent] the model API rejected the request after this command; its output was omitted from the transcript. Files are untouched; inspect selectively or take a different step.";

pub(crate) const NEUTRAL_RESET_NOTE: &str =
    "[agent] The transcript was started again from the task. Files are untouched.";

pub(crate) fn kept_transcript_named(run: &Run, name: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(run.session.join("transcripts").join(name))
        .expect("read named kept transcript");
    serde_json::from_str::<Value>(&text).expect("a JSON transcript")["items"]
        .as_array()
        .expect("the items")
        .clone()
}

pub(crate) fn openrouter_tool_call_reply(call_id: &str, command: &str) -> Answer {
    let arguments = json!({ "command": command }).to_string();
    Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": format!("gen-{call_id}"),
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": call_id,
                            "type": "function",
                            "function": { "name": "bash", "arguments": arguments },
                        }],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": format!("gen-{call_id}"),
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
            }),
            json!({
                "id": format!("gen-{call_id}"),
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ))
}
