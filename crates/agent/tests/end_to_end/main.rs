#![allow(clippy::expect_used)]

mod fake;

use fake::{Answer, Fake};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STATE_WAIT: Duration = Duration::from_secs(60);
const POLL_PAUSE: Duration = Duration::from_millis(10);
const TASK: &str = "Count the files.\n";
const PROMPT: &str = "You are a test agent.\n";
const RETRIES: u64 = 4;
const REFUSALS_MAX: u64 = 3;
const MODEL_CALL_SECONDS_MAX: u64 = 60;
const LOGIN_LIFETIME_SECONDS: u64 = 3600;
const USAGE_LIMIT_STATUS: i32 = 3;
const USAGE_LIMIT_CODE: &str = "subscription_sharing_usage_limit_exceeded";
const USAGE_LIMIT_MESSAGE: &str = "The ChatGPT user has reached their Subscription Sharing usage limit. Ask the user to try again after their usage limit resets or use an API key instead.";
const LOCKED_STATUS: i32 = 4;
const REFUSING_API_BASE: &str = "http://127.0.0.1:1";
const KILLS_WHILE_JOURNALING: usize = 20;
const WINDOW_TOKENS: u64 = 4000;
const NEAR_WINDOW_INPUT_TOKENS: u64 = 3990;
const OVER_WINDOW_INPUT_TOKENS: u64 = 4001;
const OVERFLOWING_OUTPUT_TOKENS: u64 = 20;
const REFUSED_MESSAGE: &str = "This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request. Otherwise, confirm that the access_programs.cyber parameter is set to the appropriate tier, and note that some cybersecurity requests are still limited, even when Daybreak is on.";
const REFUSED_EVENT: &str = r#"{"type":"error","sequence_number":3,"error":{"message":"This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request. Otherwise, confirm that the access_programs.cyber parameter is set to the appropriate tier, and note that some cybersecurity requests are still limited, even when Daybreak is on.","type":"invalid_request","param":null,"code":"cyber_policy"}}"#;
const WAITING_COMMAND: &str = "echo $$ > started; until [ -e release ]; do sleep 0.05; done";

static DIRECTORIES: AtomicU64 = AtomicU64::new(0);

fn smenos_binary() -> &'static Path {
    static BINARY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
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
            let target_dir = profile_dir.parent().expect("target directory");
            let binary = profile_dir.join("smenos");
            if let Some(cargo) = std::env::var_os("CARGO") {
                let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .and_then(Path::parent)
                    .expect("workspace root");
                let mut build = Command::new(cargo);
                build
                    .current_dir(workspace_root)
                    .env("CARGO_TARGET_DIR", target_dir)
                    .args([
                        "build", "--quiet", "--locked", "-p", "smenos", "--bin", "smenos",
                    ]);
                if profile_dir.file_name() == Some(std::ffi::OsStr::new("release")) {
                    build.arg("--release");
                }
                let status = build
                    .status()
                    .expect("build smenos binary for agent end-to-end tests");
                assert!(status.success(), "cargo build -p smenos failed");
            }
            assert!(
                binary.is_file(),
                "smenos binary missing at {}",
                binary.display()
            );
            binary
        })
        .as_path()
}

struct Run {
    root: PathBuf,
    session: PathBuf,
    workdir: PathBuf,
    fake: Fake,
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_secs()
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + STATE_WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(POLL_PAUSE);
    }
}

fn user(text: &str) -> Value {
    json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] })
}

fn call_arguments(call_id: &str, arguments: Value) -> Value {
    json!({
        "type": "function_call",
        "id": format!("fc_{call_id}"),
        "call_id": call_id,
        "name": "bash",
        "arguments": arguments.to_string(),
    })
}

fn call(call_id: &str, command: &str) -> Value {
    call_arguments(call_id, json!({ "command": command }))
}

fn sent(mut item: Value) -> Value {
    item.as_object_mut().expect("an item object").remove("id");
    item
}

fn message(text: &str) -> Value {
    json!({
        "type": "message",
        "id": "msg_1",
        "role": "assistant",
        "content": [{ "type": "output_text", "text": text }],
    })
}

fn stream(items: &[Value]) -> Answer {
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

fn usage() -> Value {
    json!({
        "input_tokens": 100,
        "input_tokens_details": { "cached_tokens": 40 },
        "output_tokens": 10,
    })
}

fn text(item: &Value) -> &str {
    item["content"][0]["text"].as_str().expect("a message text")
}

fn output(item: &Value) -> &str {
    assert_eq!(item["type"], "function_call_output");
    item["output"].as_str().expect("an output text")
}

impl Run {
    fn start(answers: Vec<Answer>) -> Self {
        Self::start_with(answers, LOGIN_LIFETIME_SECONDS, MODEL_CALL_SECONDS_MAX)
    }

    fn start_expiring(answers: Vec<Answer>, login_seconds: u64) -> Self {
        Self::start_with(answers, login_seconds, MODEL_CALL_SECONDS_MAX)
    }

    fn start_with(answers: Vec<Answer>, login_seconds: u64, model_call_seconds_max: u64) -> Self {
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
            "auth_base": fake.base,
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

    fn config_set(&self, key: &str, value: Value) {
        let path = self.session.join("config.json");
        let mut config: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read the config"))
                .expect("a JSON config");
        config[key] = value;
        std::fs::write(&path, config.to_string()).expect("write the config");
    }

    fn config_remove(&self, key: &str) {
        let path = self.session.join("config.json");
        let mut config: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read the config"))
                .expect("a JSON config");
        if let Some(fields) = config.as_object_mut() {
            fields.remove(key);
        }
        std::fs::write(&path, config.to_string()).expect("write the config");
    }

    fn use_proxy_socket(&self, socket: impl Into<Value>) {
        self.config_remove("auth_file");
        self.config_remove("auth_base");
        self.config_set("proxy_socket", socket.into());
    }

    fn agent(&self) -> Command {
        let mut command = Command::new(smenos_binary());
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

    fn run(&self) -> Output {
        self.agent().output().expect("run the agent")
    }

    fn run_to_reply(&self) {
        let output = self.run();
        assert!(
            output.status.success(),
            "the agent failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn inputs(&self) -> Vec<Vec<Value>> {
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

    fn journal(&self) -> Vec<Value> {
        std::fs::read_to_string(self.session.join("journal.jsonl"))
            .expect("read the journal")
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON journal line"))
            .collect()
    }

    fn events(&self) -> Vec<String> {
        self.journal()
            .iter()
            .map(|line| line["event"].as_str().expect("an event name").to_owned())
            .collect()
    }

    fn transcript(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.session.join("transcript.json"))
            .expect("read the transcript");
        serde_json::from_str::<Value>(&text).expect("a JSON transcript")["items"]
            .as_array()
            .expect("the items")
            .clone()
    }

    fn result(&self) -> String {
        std::fs::read_to_string(self.session.join("result.md")).expect("read the result")
    }

    fn wait_for_started(&self) -> PathBuf {
        let started = self.workdir.join("started");
        wait_for("the command to start", || {
            std::fs::read_to_string(&started).is_ok_and(|pid| pid.ends_with('\n'))
        });
        let pid = std::fs::read_to_string(&started).expect("read the pid");
        Path::new("/proc").join(pid.trim())
    }

    fn release(&self, process: &Path) {
        std::fs::write(self.workdir.join("release"), "").expect("release the command");
        wait_for("the command to end", || !process.exists());
    }
}

#[test]
fn a_task_takes_two_bash_calls_and_a_reply() {
    let reasoning = json!({
        "type": "reasoning",
        "id": "rs_1",
        "summary": [],
        "encrypted_content": "sealed",
    });
    let first = call("c1", "echo one > note");
    let second = call("c2", "cat note; echo two >&2; exit 3");
    let run = Run::start(vec![
        stream(&[reasoning.clone(), first.clone()]),
        stream(std::slice::from_ref(&second)),
        stream(&[message("Two files.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.result(), "Two files.");
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].json()["prompt_cache_key"],
        requests[2].json()["prompt_cache_key"]
    );
    let inputs = run.inputs();
    assert_eq!(inputs[0], vec![user(TASK)]);
    let input = &inputs[2];
    assert_eq!(input.len(), 6);
    assert_eq!(input[0], user(TASK));
    assert_eq!(input[1], sent(reasoning));
    assert_eq!(input[2], sent(first));
    assert_eq!(input[3]["call_id"], "c1");
    assert!(output(&input[3]).starts_with("[exit 0, "));
    assert!(output(&input[3]).ends_with(" s]"));
    assert_eq!(input[4], sent(second));
    assert_eq!(input[5]["call_id"], "c2");
    assert!(output(&input[5]).starts_with("one\ntwo\n[exit 3, "));
    let transcript = run.transcript();
    assert_eq!(transcript[..6], input[..]);
    assert_eq!(transcript[6], sent(message("Two files.")));
    assert_eq!(transcript.len(), 7);
    assert_eq!(
        run.events(),
        ["model", "tool", "model", "tool", "model", "end"]
    );
    let journal = run.journal();
    assert_eq!(journal[0]["input_tokens"], 100);
    assert_eq!(journal[0]["cached_input_tokens"], 40);
    assert_eq!(journal[0]["output_tokens"], 10);
    assert!(journal[0]["seconds"].is_f64());
    assert_eq!(journal[3]["command"], "cat note; echo two >&2; exit 3");
    assert_eq!(journal[3]["exit"], 3);
    assert_eq!(journal[5]["reason"], "reply");
    assert!(!run.session.join("state/accepted.json").exists());
}

#[test]
fn the_request_has_the_required_fields_and_no_forbidden_ones() {
    let run = Run::start(vec![stream(&[message("Done.")])]);
    run.run_to_reply();
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/responses");
    assert_eq!(requests[0].header("authorization"), "Bearer access-current");
    let body = requests[0].json();
    assert_eq!(body["prompt_cache_key"], requests[0].header("session_id"));
    assert_eq!(body["model"], "model-under-test");
    assert_eq!(body["instructions"], PROMPT);
    assert_eq!(body["input"], json!([user(TASK)]));
    assert_eq!(body["reasoning"], json!({ "effort": "high" }));
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["parallel_tool_calls"], false);
    assert!(
        !body["prompt_cache_key"]
            .as_str()
            .expect("a cache key")
            .is_empty()
    );
    let tools = body["tools"].as_array().expect("the tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["name"], "bash");
    assert!(
        tools[0]["description"]
            .as_str()
            .expect("a description")
            .contains("nohup")
    );
    assert_eq!(
        tools[0]["parameters"]["properties"]["command"]["type"],
        "string"
    );
    assert_eq!(
        tools[0]["parameters"]["properties"]["timeout_seconds"]["type"],
        "integer"
    );
    assert_eq!(tools[0]["parameters"]["required"], json!(["command"]));
    for forbidden in [
        "previous_response_id",
        "max_output_tokens",
        "temperature",
        "metadata",
    ] {
        assert!(
            body.get(forbidden).is_none(),
            "the request carries {forbidden}"
        );
    }
}

#[test]
fn a_command_is_killed_at_its_timeout() {
    let run = Run::start(vec![
        stream(&[call_arguments(
            "c1",
            json!({ "command": "sleep 1000 & echo $! > child; echo begun; wait", "timeout_seconds": 1 }),
        )]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let input = &run.inputs()[1];
    assert!(output(&input[2]).starts_with("begun\n[killed after "));
    assert!(output(&input[2]).ends_with(" s]"));
    let child = std::fs::read_to_string(run.workdir.join("child")).expect("the child's pid");
    let child = Path::new("/proc").join(child.trim());
    wait_for("the command's child to end", || !child.exists());
    let journal = run.journal();
    assert_eq!(journal[1]["killed"], true);
    assert_eq!(journal[1]["exit"], Value::Null);
}

fn bwrap_agent(run: &Run) -> Command {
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
        .arg(smenos_binary())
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

fn wait_for_exit(command: &mut Command, limit: Duration) -> Output {
    let mut child = command.spawn().expect("start the process");
    let deadline = Instant::now() + limit;
    loop {
        if child.try_wait().expect("poll the process").is_some() {
            return child.wait_with_output().expect("read process output");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("process did not exit within {limit:?}");
        }
        std::thread::sleep(POLL_PAUSE);
    }
}

#[test]
fn a_command_with_a_grandchild_holding_stdout_is_killed_promptly() {
    let run = Run::start(vec![
        stream(&[call_arguments(
            "c1",
            json!({
                "command": "sh -c 'sleep 60; true' & echo $! > grandchild; echo begun; wait",
                "timeout_seconds": 1
            }),
        )]),
        stream(&[message("Done.")]),
    ]);
    let output_result = wait_for_exit(&mut run.agent(), Duration::from_secs(15));
    assert!(
        output_result.status.success(),
        "the agent failed: {}",
        String::from_utf8_lossy(&output_result.stderr)
    );
    let input = &run.inputs()[1];
    assert!(output(&input[2]).starts_with("begun\n[killed after "));
    assert!(output(&input[2]).ends_with(" s]"));
    let grandchild =
        std::fs::read_to_string(run.workdir.join("grandchild")).expect("the grandchild's pid");
    let grandchild = Path::new("/proc").join(grandchild.trim());
    wait_for("the command's grandchild to end", || !grandchild.exists());
    let journal = run.journal();
    assert_eq!(journal[1]["killed"], true);
    assert_eq!(journal[1]["exit"], Value::Null);
    let seconds = journal[1]["seconds"].as_f64().expect("elapsed seconds");
    assert!(seconds < 10.0, "command took {seconds}s to be killed");
}

#[test]
fn a_command_is_killed_at_its_timeout_inside_bwrap_pid_namespace() {
    let run = Run::start(vec![
        stream(&[call_arguments(
            "c1",
            json!({
                "command": "echo $$ > shell_pid; sh -c 'sleep 60; true' & echo $! > child_pid; echo begun; wait",
                "timeout_seconds": 1
            }),
        )]),
        stream(&[call_arguments(
            "c2",
            json!({
                "command": "pid=$(cat child_pid); until [ ! -d \"/proc/$pid\" ]; do sleep 0.01; done; echo gone",
                "timeout_seconds": 5
            }),
        )]),
        stream(&[message("Done.")]),
    ]);
    let output_result = wait_for_exit(&mut bwrap_agent(&run), Duration::from_secs(15));
    assert!(
        output_result.status.success(),
        "the agent under bwrap failed: {}",
        String::from_utf8_lossy(&output_result.stderr)
    );
    let shell_pid: u32 = std::fs::read_to_string(run.workdir.join("shell_pid"))
        .expect("read shell pid")
        .trim()
        .parse()
        .expect("numeric shell pid");
    assert!(
        (2..=64).contains(&shell_pid),
        "expected low pid inside bwrap pid namespace, got {shell_pid}"
    );
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert!(output(&inputs[1][2]).starts_with("begun\n[killed after "));
    assert!(output(&inputs[1][2]).ends_with(" s]"));
    assert!(output(&inputs[2][4]).starts_with("gone\n[exit 0, "));
    let journal = run.journal();
    assert_eq!(journal[1]["killed"], true);
    assert_eq!(journal[1]["exit"], Value::Null);
    let seconds = journal[1]["seconds"].as_f64().expect("elapsed seconds");
    assert!(seconds < 10.0, "command took {seconds}s to be killed");
}

#[test]
fn a_timed_out_command_survives_poisoned_env_and_setpgid_escape() {
    let escape = r#"exec python3 -c 'import os, time
r, w = os.pipe()
p = os.fork()
if p == 0:
    os.close(r)
    os.setpgid(0, 0)
    os.write(w, b"x")
    os.close(w)
    time.sleep(60)
else:
    os.close(w)
    os.read(r, 1)
    os.close(r)
    os.setpgid(0, p)
    print("escaped", flush=True)
    time.sleep(60)'"#;
    let run = Run::start(vec![
        stream(&[call_arguments(
            "c1",
            json!({ "command": escape, "timeout_seconds": 1 }),
        )]),
        stream(&[message("Done.")]),
    ]);
    let mut command = bwrap_agent(&run);
    command.env("BASH_FUNC_builtin%%", "() { :; }");
    let output_result = wait_for_exit(&mut command, Duration::from_secs(15));
    assert!(
        output_result.status.success(),
        "the agent under bwrap failed: {}",
        String::from_utf8_lossy(&output_result.stderr)
    );
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert!(output(&inputs[1][2]).starts_with("escaped\n[killed after "));
    assert!(output(&inputs[1][2]).ends_with(" s]"));
    let journal = run.journal();
    assert_eq!(journal[1]["killed"], true);
    assert_eq!(journal[1]["exit"], Value::Null);
    let seconds = journal[1]["seconds"].as_f64().expect("elapsed seconds");
    assert!(seconds < 10.0, "command took {seconds}s to be killed");
}

fn cut_line(run: &Run, left_out: u64, name: &str) -> String {
    format!(
        "\n[agent] {left_out} bytes of output left out here: the limit is 64; the whole output is in {}\n",
        run.session
            .canonicalize()
            .expect("resolve the session")
            .join("outputs")
            .join(name)
            .display()
    )
}

fn kept_outputs(run: &Run) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(run.session.join("outputs"))
        .expect("list the outputs")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .into_string()
                .expect("a UTF-8 name")
        })
        .collect();
    names.sort();
    names
}

#[test]
fn a_long_output_is_cut_in_the_middle_and_kept_whole_in_a_file() {
    let run = Run::start(vec![
        stream(&[call(
            "c1",
            "printf 'a%.0s' $(seq 100); printf '\\377'; printf 'b%.0s' $(seq 100)",
        )]),
        stream(&[call(
            "c2",
            "tail -c +33 \"$SMENOS_SESSION/outputs/1-1\" | head -c 8",
        )]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let input = &run.inputs()[2];
    let expected = format!(
        "{}{}{}\n[exit 0, ",
        "a".repeat(32),
        cut_line(&run, 137, "1-1"),
        "b".repeat(32)
    );
    assert!(
        output(&input[2]).starts_with(&expected),
        "{}",
        output(&input[2])
    );
    assert!(output(&input[4]).starts_with("aaaaaaaa\n[exit 0, "));
    let mut whole = vec![b'a'; 100];
    whole.push(0xff);
    whole.extend([b'b'; 100]);
    assert_eq!(
        std::fs::read(run.session.join("outputs/1-1")).expect("read the kept output"),
        whole
    );
    assert_eq!(kept_outputs(&run), ["1-1"]);
}

#[test]
fn an_output_within_the_limit_leaves_no_file() {
    let run = Run::start(vec![
        stream(&[call("c1", "printf 'a%.0s' $(seq 64)")]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let input = &run.inputs()[1];
    assert!(output(&input[2]).starts_with(&format!("{}\n[exit 0, ", "a".repeat(64))));
    assert!(kept_outputs(&run).is_empty());
    assert!(!run.session.join("state/output").exists());
}

#[test]
fn cut_outputs_of_one_reply_of_later_turns_and_after_a_resume_are_all_kept() {
    let long = |letter: &str| format!("printf '{letter}%.0s' $(seq 100)");
    let run = Run::start(vec![
        stream(&[call("c1", &long("a")), call("c2", &long("b"))]),
        stream(&[call("c3", "true"), call("c4", &long("c"))]),
        stream(&[call("c5", WAITING_COMMAND)]),
        stream(&[call("c6", &long("d"))]),
        stream(&[message("Done.")]),
    ]);
    let mut agent = run.agent().spawn().expect("start the agent");
    let process = run.wait_for_started();
    agent.kill().expect("kill the agent");
    agent.wait().expect("wait for the agent");
    run.release(&process);
    assert_eq!(kept_outputs(&run), ["1-1", "1-2", "2-2"]);
    run.run_to_reply();
    assert_eq!(kept_outputs(&run), ["1-1", "1-2", "2-2", "4-1"]);
    for (name, letter) in [("1-1", "a"), ("1-2", "b"), ("2-2", "c"), ("4-1", "d")] {
        assert_eq!(
            std::fs::read_to_string(run.session.join("outputs").join(name))
                .expect("read a kept output"),
            letter.repeat(100)
        );
    }
    let transcript = run.transcript();
    let outputs: Vec<&str> = transcript
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(output)
        .collect();
    assert!(outputs[0].contains(&cut_line(&run, 36, "1-1")));
    assert!(outputs[1].contains(&cut_line(&run, 36, "1-2")));
    assert!(outputs[3].contains(&cut_line(&run, 36, "2-2")));
    assert!(outputs[5].contains(&cut_line(&run, 36, "4-1")));
}

#[test]
fn the_tool_description_states_the_output_limit() {
    let run = Run::start(vec![stream(&[message("Done.")])]);
    run.run_to_reply();
    let description = run.fake.requests()[0].json()["tools"][0]["description"]
        .as_str()
        .expect("a description")
        .to_owned();
    assert!(
        description.contains("Output over 64 bytes is cut in the middle; the whole output is then kept in a file the result names."),
        "{description}"
    );
}

#[test]
fn the_tool_description_states_the_default_and_maximum_timeout() {
    let run = Run::start(vec![stream(&[message("Done.")])]);
    run.run_to_reply();
    let description = run.fake.requests()[0].json()["tools"][0]["description"]
        .as_str()
        .expect("a description")
        .to_owned();
    assert!(
        description.contains("After timeout_seconds (default 30, maximum 60) the command and everything it started are killed and the result ends with `[killed after S s]`."),
        "{description}"
    );
}

#[test]
fn a_timeout_outside_the_configured_range_is_rejected_without_running_bash() {
    let run = Run::start(vec![
        stream(&[call_arguments(
            "c1",
            json!({ "command": "touch ran", "timeout_seconds": 0 }),
        )]),
        stream(&[call_arguments(
            "c2",
            json!({ "command": "touch ran", "timeout_seconds": 61 }),
        )]),
        stream(&[call_arguments(
            "c3",
            json!({ "command": "echo ok", "timeout_seconds": 60 }),
        )]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 4);
    let input = &inputs[3];
    assert_eq!(input[2]["call_id"], "c1");
    assert_eq!(
        output(&input[2]),
        "[agent] timeout_seconds is 0; give an integer from 1 to 60"
    );
    assert_eq!(input[4]["call_id"], "c2");
    assert_eq!(
        output(&input[4]),
        "[agent] timeout_seconds is 61; give an integer from 1 to 60"
    );
    assert_eq!(input[6]["call_id"], "c3");
    assert!(output(&input[6]).starts_with("ok\n[exit 0, "));
    assert!(!run.workdir.join("ran").exists());
    assert_eq!(
        run.events(),
        ["model", "model", "model", "tool", "model", "end"]
    );
}

#[test]
fn an_invalid_bash_timeout_configuration_is_rejected() {
    for (timeout, timeout_max, expected) in [
        (
            0,
            60,
            "agent: bash_timeout_seconds is 0; give seconds above zero\n",
        ),
        (
            30,
            29,
            "agent: bash_timeout_seconds_max is 29, below bash_timeout_seconds (30); give at least 30\n",
        ),
    ] {
        let run = Run::start(Vec::new());
        let config_path = run.session.join("config.json");
        let mut config: Value =
            serde_json::from_slice(&std::fs::read(&config_path).expect("read the config"))
                .expect("a JSON config");
        config["bash_timeout_seconds"] = json!(timeout);
        config["bash_timeout_seconds_max"] = json!(timeout_max);
        std::fs::write(&config_path, config.to_string()).expect("write the config");
        let output = run.run();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(String::from_utf8_lossy(&output.stderr), expected);
        assert!(run.fake.requests().is_empty());
        assert!(!run.session.join("journal.jsonl").exists());
    }
}

#[test]
fn a_call_that_is_not_a_bash_command_is_answered_with_the_reason() {
    let mut unknown = call("c2", "true");
    unknown["name"] = json!("python");
    let run = Run::start(vec![
        stream(&[call_arguments("c1", json!({ "cmd": "true" }))]),
        stream(&[unknown]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let input = &run.inputs()[2];
    assert!(output(&input[2]).starts_with("[agent] the arguments were not accepted: "));
    assert_eq!(
        output(&input[4]),
        "[agent] there is no tool \"python\"; the only tool is bash"
    );
}

#[test]
fn a_command_with_a_nul_byte_is_rejected_without_crashing() {
    let run = Run::start(vec![
        stream(&[call("c1", "echo before\0after")]),
        stream(&[call("c2", "echo ok")]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 3);
    let input = &inputs[2];
    assert_eq!(input[2]["call_id"], "c1");
    assert_eq!(
        output(&input[2]),
        "[agent] the command contains a NUL byte; remove it and try again"
    );
    assert_eq!(input[4]["call_id"], "c2");
    assert!(output(&input[4]).starts_with("ok\n[exit 0, "));
    assert_eq!(run.events(), ["model", "model", "tool", "model", "end"]);
}

#[test]
fn an_inbox_file_becomes_a_user_message() {
    let run = Run::start(vec![
        stream(&[call("c1", "echo third > \"$SMENOS_SESSION/inbox/c.md\"")]),
        stream(&[message("Done.")]),
    ]);
    let inbox = run.session.join("inbox");
    std::fs::create_dir(&inbox).expect("create the inbox");
    std::fs::write(inbox.join("b.md"), "second").expect("write an inbox file");
    std::fs::write(inbox.join("a.md"), "first").expect("write an inbox file");
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs[0], vec![user(TASK), user("first"), user("second")]);
    assert_eq!(inputs[1].len(), 6);
    assert_eq!(inputs[1][5], user("third\n"));
    assert_eq!(
        std::fs::read_dir(&inbox).expect("list the inbox").count(),
        0
    );
}

#[test]
fn bash_edits_to_transcript_are_overwritten_and_turns_append_no_meter() {
    let first = call(
        "c1",
        "echo one > note; cp edited.json \"$SMENOS_SESSION/transcript.json\"",
    );
    let second = call(
        "c2",
        "echo nonsense > \"$SMENOS_SESSION/transcript.json\"; cat note",
    );
    let run = Run::start(vec![
        stream(std::slice::from_ref(&first)),
        stream(std::slice::from_ref(&second)),
        stream(&[message("Done.")]),
    ]);
    let edited = json!({ "items": [user("A shorter task.")] });
    std::fs::write(run.workdir.join("edited.json"), edited.to_string()).expect("write the edit");
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 3);
    assert_eq!(inputs[0], vec![user(TASK)]);
    for request_input in &inputs {
        for item in request_input {
            if item["role"] == "user" {
                assert!(
                    !text(item).starts_with("[agent] turn "),
                    "unexpected meter message: {item}"
                );
            }
        }
    }
    assert_eq!(inputs[1].len(), 3);
    assert_eq!(inputs[1][0], user(TASK));
    assert_eq!(inputs[1][1], sent(first));
    assert_eq!(inputs[1][2]["call_id"], "c1");
    assert!(output(&inputs[1][2]).starts_with("[exit 0, "));
    assert_eq!(inputs[2].len(), 5);
    assert_eq!(inputs[2][..3], inputs[1][..]);
    assert_eq!(inputs[2][3], sent(second));
    assert_eq!(inputs[2][4]["call_id"], "c2");
    assert!(output(&inputs[2][4]).starts_with("one\n[exit 0, "));
    assert_eq!(
        run.events(),
        ["model", "tool", "model", "tool", "model", "end"]
    );
    assert!(!run.session.join("state/accepted.json").exists());
    let transcript = run.transcript();
    assert_eq!(transcript.len(), 6);
    assert_eq!(transcript[..5], inputs[2][..]);
    assert_eq!(transcript[5], sent(message("Done.")));
    let state: Value = serde_json::from_slice(
        &std::fs::read(run.session.join("state/state.json")).expect("read state"),
    )
    .expect("state json");
    assert_eq!(state["turns"], 3);
    assert_eq!(state["input_tokens"], 300);
    assert_eq!(state["cached_input_tokens"], 120);
    assert_eq!(state["output_tokens"], 30);
    assert!(state.get("transcript_sha256").is_none());
}

fn reasoning() -> Value {
    json!({
        "type": "reasoning",
        "id": "rs_1",
        "summary": [],
        "encrypted_content": "sealed",
    })
}

#[test]
fn a_prepopulated_transcript_is_loaded_and_resumed_without_edit_notices() {
    let run = Run::start(vec![
        stream(&[message("First reply.")]),
        stream(&[message("Second reply.")]),
    ]);
    let seeded = json!({ "items": [user("Seeded task.")] });
    std::fs::write(run.session.join("transcript.json"), seeded.to_string())
        .expect("write seeded transcript");
    run.run_to_reply();
    assert_eq!(run.result(), "First reply.");
    assert!(!run.session.join("state/accepted.json").exists());
    assert_eq!(
        run.transcript(),
        vec![user("Seeded task."), sent(message("First reply."))]
    );
    std::fs::write(run.session.join("inbox/next.md"), "Follow up.").expect("write inbox");
    run.run_to_reply();
    assert_eq!(run.result(), "Second reply.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0], vec![user("Seeded task.")]);
    assert_eq!(
        inputs[1],
        vec![
            user("Seeded task."),
            sent(message("First reply.")),
            user("Follow up."),
        ]
    );
    assert_eq!(run.events(), ["model", "end", "model", "end"]);
}

#[test]
fn a_request_rejected_inside_the_stream_without_an_edit_ends_the_run() {
    for event in [
        json!({ "type": "error", "error": { "message": "the input is wrong", "type": "invalid_request_error" } }),
        json!({ "type": "response.failed", "response": { "error": {
            "message": "the input is wrong",
            "type": "invalid_request_error",
        } } }),
    ] {
        let run = Run::start(vec![Answer::Stream(vec![event])]);
        let output = run.run();
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains("the input is wrong"));
        assert_eq!(run.fake.requests().len(), 1);
        assert_eq!(run.events(), ["end"]);
    }
}

fn refused_in_stream() -> Value {
    serde_json::from_str(REFUSED_EVENT).expect("the recorded event")
}

#[test]
fn a_task_refused_inside_the_stream_ends_the_run_with_the_apis_message() {
    let run = Run::start(vec![Answer::Stream(vec![refused_in_stream()])]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains(REFUSED_MESSAGE));
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(run.events(), ["end"]);
    assert_eq!(run.transcript(), vec![user(TASK)]);
    assert!(kept_transcripts(&run).is_empty());
}

#[test]
fn a_transcript_refused_in_mid_run_is_started_again_from_the_task() {
    let rejection = json!({ "error": { "message": "the input is wrong" } });
    for (refusal, error) in [
        (
            Answer::Stream(vec![refused_in_stream()]),
            refused_in_stream().to_string(),
        ),
        (
            Answer::Status(400, rejection.clone()),
            format!("status 400: {rejection}"),
        ),
        (
            Answer::Status(422, rejection.clone()),
            format!("status 422: {rejection}"),
        ),
    ] {
        let first = call("c1", "echo one > note");
        let second_refusal = match &refusal {
            Answer::Stream(events) => Answer::Stream(events.clone()),
            Answer::Status(status, body) => Answer::Status(*status, body.clone()),
            _ => unreachable!("test only uses stream or status"),
        };
        let run = Run::start(vec![
            stream(std::slice::from_ref(&first)),
            refusal,
            second_refusal,
            stream(&[message("Done.")]),
        ]);
        let finished = run.run();
        assert!(finished.status.success());
        let inputs = run.inputs();
        assert_eq!(inputs.len(), 4);
        assert_eq!(inputs[1].len(), 3);
        assert_eq!(inputs[2].len(), 3);
        assert_eq!(inputs[2][0], user(TASK));
        assert_eq!(inputs[2][1], sent(first));
        assert_eq!(output(&inputs[2][2]), ROLLBACK_OUTPUT_STUB);
        assert_eq!(inputs[3], vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
        assert!(!text(&inputs[3][1]).contains("transcripts/"));
        assert!(!text(&inputs[3][1]).contains(&error));
        assert_eq!(kept_transcript_named(&run, "1.json"), inputs[1]);
        assert_eq!(kept_transcript_named(&run, "1-2.json"), inputs[2]);
        assert_eq!(kept_transcripts(&run), ["1-2.json", "1.json"]);
        assert_eq!(
            std::fs::read_to_string(run.workdir.join("note")).expect("the note"),
            "one\n"
        );
        assert_eq!(
            run.events(),
            ["model", "tool", "rejected", "rejected", "model", "end"]
        );
        let journal = run.journal();
        assert_eq!(journal[2]["action"], "rollback");
        assert_eq!(journal[2]["turn"], 1);
        assert_eq!(journal[2]["error"], error);
        assert_eq!(journal[2]["kept"], "transcripts/1.json");
        assert!(journal[2]["at"].is_u64());
        assert_eq!(journal[3]["action"], "reset");
        assert_eq!(journal[3]["turn"], 1);
        assert_eq!(journal[3]["error"], error);
        assert_eq!(journal[3]["kept"], "transcripts/1-2.json");
        assert!(journal[3]["at"].is_u64());
        let transcript = run.transcript();
        assert_eq!(transcript[..2], inputs[3][..]);
        assert_eq!(transcript[2], sent(message("Done.")));
        assert_eq!(transcript.len(), 3);
        let lines = trace(&finished);
        assert_eq!(
            traced_inputs(&lines),
            [inputs[0].clone(), inputs[3].clone()]
        );
    }
}

#[test]
fn a_transcript_refused_again_right_after_it_was_started_again_ends_the_run() {
    let run = Run::start(vec![
        stream(&[call("c1", "echo one > note")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains(REFUSED_MESSAGE));
    assert_eq!(run.fake.requests().len(), 4);
    assert_eq!(
        run.events(),
        ["model", "tool", "rejected", "rejected", "end"]
    );
    assert_eq!(kept_transcripts(&run), ["1-2.json", "1.json"]);
    let again = run.run();
    assert_eq!(again.status.code(), Some(1));
    assert_eq!(run.fake.requests().len(), 5);
    assert_eq!(kept_transcripts(&run), ["1-2.json", "1.json"]);
}

#[test]
fn repeated_refusals_stop_after_refusals_max() {
    let run = Run::start(vec![
        stream(&[call("c1", "echo one")]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[call("c2", "echo two")]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[call("c3", "echo three")]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    run.config_set("refusals_max", json!(2));
    let result = run.run();
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("gave up after 2 refused transcripts: "));
    assert!(stderr.contains(REFUSED_MESSAGE));
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 6);
    assert_eq!(output(&inputs[2][2]), ROLLBACK_OUTPUT_STUB);
    assert_eq!(output(&inputs[4][4]), ROLLBACK_OUTPUT_STUB);
    assert_eq!(kept_transcripts(&run), ["1.json", "2.json", "3.json"]);
    assert_eq!(run.transcript(), vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
    assert_eq!(
        run.events(),
        [
            "model", "tool", "rejected", "model", "tool", "rejected", "model", "tool", "rejected",
            "end"
        ]
    );
    let journal = run.journal();
    assert_eq!(journal[2]["action"], "rollback");
    assert_eq!(journal[5]["action"], "rollback");
    assert_eq!(journal[8]["action"], "reset");
    let end = journal.last().expect("an end event");
    assert_eq!(end["reason"], "failed");
    assert!(
        end["error"]
            .as_str()
            .expect("an error")
            .starts_with("gave up after 2 refused transcripts: ")
    );
}

#[test]
fn a_mid_run_refusal_ends_immediately_when_refusals_max_is_zero() {
    let run = Run::start(vec![
        stream(&[call("c1", "echo one")]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    run.config_set("refusals_max", json!(0));
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 0 refused transcripts: "));
    assert!(stderr.contains(REFUSED_MESSAGE));
    assert_eq!(run.fake.requests().len(), 2);
    assert_eq!(run.events(), ["model", "tool", "end"]);
    assert!(kept_transcripts(&run).is_empty());
}

#[test]
fn an_expiring_login_is_refreshed_and_rotated() {
    let run = Run::start_expiring(
        vec![
            Answer::Status(
                200,
                json!({ "access_token": "access-next", "refresh_token": "refresh-next", "expires_in": 7200 }),
            ),
            stream(&[message("Done.")]),
        ],
        200,
    );
    let before = unix_seconds();
    let output = run.run();
    assert!(output.status.success());
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/api/accounts/oauth/token");
    assert_eq!(
        requests[0].header("content-type"),
        "application/x-www-form-urlencoded"
    );
    let mut form: Vec<&str> = requests[0].body.split('&').collect();
    form.sort();
    assert_eq!(
        form,
        [
            "client_id=client-1",
            "grant_type=refresh_token",
            "refresh_token=refresh-current",
            "resource=https%3A%2F%2Fapi.openai.com%2Fv1",
        ]
    );
    assert_eq!(requests[1].header("authorization"), "Bearer access-next");
    let login_path = run.root.join("auth.json");
    let login: Value =
        serde_json::from_slice(&std::fs::read(&login_path).expect("read the login")).expect("JSON");
    assert_eq!(login["access_token"], "access-next");
    assert_eq!(login["refresh_token"], "refresh-next");
    assert_eq!(login["client_id"], "client-1");
    let expires_at = login["expires_at"].as_u64().expect("an expiry");
    assert!((before + 7200..=unix_seconds() + 7200).contains(&expires_at));
    let mode = std::fs::metadata(&login_path)
        .expect("login metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let mut printed = output.stdout;
    printed.extend(output.stderr);
    printed.extend(std::fs::read(run.session.join("journal.jsonl")).expect("journal"));
    let printed = String::from_utf8(printed).expect("UTF-8 output");
    for token in [
        "access-current",
        "refresh-current",
        "access-next",
        "refresh-next",
    ] {
        assert!(!printed.contains(token), "{token} was printed or journaled");
    }
}

#[test]
fn a_refused_refresh_ends_the_run_and_keeps_the_login() {
    let run = Run::start_expiring(
        vec![Answer::Status(401, json!({ "error": "invalid_grant" }))],
        200,
    );
    let login_before = std::fs::read(run.root.join("auth.json")).expect("read the login");
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("refused with status 401; log in again")
    );
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(
        std::fs::read(run.root.join("auth.json")).expect("read the login"),
        login_before
    );
    assert_eq!(run.events(), ["end"]);
}

#[test]
fn a_refresh_that_fails_in_passing_is_retried() {
    let run = Run::start_expiring(
        vec![
            Answer::Status(503, json!({ "error": "unavailable" })),
            Answer::Hangup,
            Answer::Status(
                200,
                json!({ "access_token": "access-next", "refresh_token": "refresh-next", "expires_in": 7200 }),
            ),
            stream(&[message("Done.")]),
        ],
        200,
    );
    run.run_to_reply();
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3].header("authorization"), "Bearer access-next");
    assert_eq!(run.events(), ["retry", "retry", "model", "end"]);
}

#[test]
fn a_refresh_that_stalls_is_cut_and_retried() {
    let run = Run::start_with(
        vec![
            Answer::Silence,
            Answer::Status(
                200,
                json!({ "access_token": "access-next", "refresh_token": "refresh-next", "expires_in": 7200 }),
            ),
            stream(&[message("Done.")]),
        ],
        200,
        1,
    );
    run.run_to_reply();
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].header("authorization"), "Bearer access-next");
    assert_eq!(run.events(), ["retry", "model", "end"]);
}

#[test]
fn an_agent_killed_during_a_command_resumes() {
    let waiting = call("c1", WAITING_COMMAND);
    let run = Run::start(vec![
        stream(std::slice::from_ref(&waiting)),
        stream(&[message("Done.")]),
    ]);
    let mut agent = run.agent().spawn().expect("start the agent");
    let process = run.wait_for_started();
    agent.kill().expect("kill the agent");
    agent.wait().expect("wait for the agent");
    run.release(&process);
    assert_eq!(run.transcript(), vec![user(TASK), sent(waiting.clone())]);
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    let input = &inputs[1];
    assert_eq!(input.len(), 3);
    assert_eq!(input[1], sent(waiting));
    assert_eq!(input[2]["call_id"], "c1");
    assert!(
        output(&input[2])
            .starts_with("[agent] the agent process stopped before this call finished")
    );
    assert_eq!(run.result(), "Done.");
    let requests = run.fake.requests();
    assert_eq!(
        requests[0].json()["prompt_cache_key"],
        requests[1].json()["prompt_cache_key"]
    );
    let transcript = run.transcript();
    assert_eq!(transcript.len(), 4);
    assert_eq!(transcript[3], sent(message("Done.")));
    let state: Value = serde_json::from_slice(
        &std::fs::read(run.session.join("state/state.json")).expect("read state"),
    )
    .expect("state json");
    assert_eq!(state["turns"], 2);
    assert_eq!(state["input_tokens"], 200);
    assert_eq!(state["cached_input_tokens"], 80);
    assert_eq!(state["output_tokens"], 20);
}

#[test]
fn the_usage_limit_ends_the_run_with_its_own_status() {
    let run = Run::start(vec![Answer::Status(
        429,
        json!({ "error": { "code": USAGE_LIMIT_CODE } }),
    )]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert_eq!(run.fake.requests().len(), 1);
    let journal = run.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "usage_limit");
    assert_eq!(
        journal[0]["message"],
        r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded"}}"#
    );
    assert!(!run.session.join("result.md").exists());
}

fn usage_limit_reported(answer: Answer) {
    let run = Run::start(vec![answer]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "agent: the subscription's usage limit is reached: {}\n",
            json!(USAGE_LIMIT_MESSAGE)
        )
    );
    assert_eq!(run.fake.requests().len(), 1);
    let journal = run.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "usage_limit");
    assert_eq!(journal[0]["message"], USAGE_LIMIT_MESSAGE);
}

#[test]
fn a_usage_limit_in_an_error_body_ends_the_agent_with_the_apis_message() {
    usage_limit_reported(Answer::Status(
        429,
        json!({ "error": { "code": USAGE_LIMIT_CODE, "message": USAGE_LIMIT_MESSAGE } }),
    ));
}

#[test]
fn a_usage_limit_inside_the_stream_ends_the_agent_with_the_apis_message() {
    usage_limit_reported(Answer::Stream(vec![json!({
        "type": "error",
        "error": { "code": USAGE_LIMIT_CODE, "message": USAGE_LIMIT_MESSAGE },
    })]));
    usage_limit_reported(Answer::Stream(vec![json!({
        "type": "response.failed",
        "response": { "error": { "code": USAGE_LIMIT_CODE, "message": USAGE_LIMIT_MESSAGE } },
    })]));
}

#[test]
fn a_usage_limit_event_without_a_message_is_reported_as_received() {
    let event = json!({ "type": "error", "code": USAGE_LIMIT_CODE });
    let run = Run::start(vec![Answer::Stream(vec![event.clone()])]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "agent: the subscription's usage limit is reached: {}\n",
            json!(event.to_string())
        )
    );
    assert_eq!(run.journal()[0]["message"], event.to_string());
}

#[test]
fn a_second_process_on_the_session_is_refused() {
    let run = Run::start(vec![
        stream(&[call("c1", WAITING_COMMAND)]),
        stream(&[message("Done.")]),
    ]);
    let first = run.agent().spawn().expect("start the first agent");
    let process = run.wait_for_started();
    let second = run.run();
    assert_eq!(second.status.code(), Some(LOCKED_STATUS));
    assert_eq!(
        String::from_utf8_lossy(&second.stderr),
        "agent: another process runs this session\n"
    );
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(run.events(), ["model"]);
    run.release(&process);
    let first = first.wait_with_output().expect("wait for the first agent");
    assert!(first.status.success());
    assert_eq!(run.result(), "Done.");
}

#[test]
fn failed_calls_are_retried() {
    let run = Run::start(vec![
        Answer::Status(503, json!({ "error": { "message": "overloaded" } })),
        Answer::Status(429, json!({ "error": { "code": "rate_limit_exceeded" } })),
        Answer::Stream(vec![
            json!({ "type": "response.output_item.done", "item": message("Half") }),
        ]),
        Answer::Stream(vec![
            json!({ "type": "response.failed", "response": { "error": { "code": "server_error" } } }),
        ]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.fake.requests().len(), 5);
    assert_eq!(run.result(), "Done.");
    assert_eq!(
        run.events(),
        ["retry", "retry", "retry", "retry", "model", "end"]
    );
    assert_eq!(run.transcript(), vec![user(TASK), sent(message("Done."))]);
}

fn half_stalled() -> Answer {
    Answer::Stall(vec![
        json!({ "type": "response.output_item.done", "item": message("Half") }),
    ])
}

fn half() -> Answer {
    Answer::Stream(vec![
        json!({ "type": "response.output_item.done", "item": message("Half") }),
    ])
}

fn cut_off(items: &[Value], details: &Value) -> Answer {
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

#[test]
fn a_lost_connection_is_retried_beyond_the_configured_count() {
    let mut answers = Vec::new();
    for _ in 0..=RETRIES {
        answers.push(Answer::Hangup);
        answers.push(half());
    }
    answers.push(stream(&[message("Done.")]));
    let run = Run::start(answers);
    run.run_to_reply();
    let lost = 2 * (RETRIES as usize + 1);
    assert_eq!(run.fake.requests().len(), lost + 1);
    assert_eq!(run.result(), "Done.");
    let journal = run.journal();
    assert_eq!(journal.len(), lost + 2);
    for (index, event) in journal[..lost].iter().enumerate() {
        assert_eq!(event["event"], "retry");
        assert_eq!(event["retry"], index + 1);
    }
    assert!(
        journal[0]["reason"]
            .as_str()
            .expect("a reason")
            .contains("failed: io: ")
    );
    assert_eq!(
        journal[1]["reason"],
        "the stream ended before response.completed"
    );
    assert_eq!(journal[lost]["event"], "model");
    assert_eq!(run.transcript(), vec![user(TASK), sent(message("Done."))]);
}

#[test]
fn a_refused_connection_is_retried_until_the_agent_is_stopped() {
    let run = Run::start(Vec::new());
    let config_path = run.session.join("config.json");
    let mut config: Value =
        serde_json::from_slice(&std::fs::read(&config_path).expect("read the config"))
            .expect("a JSON config");
    config["api_base"] = json!(REFUSING_API_BASE);
    std::fs::write(&config_path, config.to_string()).expect("write the config");
    let mut agent = run.agent().spawn().expect("start the agent");
    let journal_path = run.session.join("journal.jsonl");
    wait_for("more retries than the configured count", || {
        std::fs::read_to_string(&journal_path)
            .is_ok_and(|journal| journal.lines().count() > 2 * RETRIES as usize)
    });
    assert!(agent.try_wait().expect("poll the agent").is_none());
    agent.kill().expect("kill the agent");
    agent.wait().expect("wait for the agent");
    assert!(run.fake.requests().is_empty());
    let journal = run.journal();
    assert!(journal.iter().all(|event| event["event"] == "retry"));
    assert!(
        journal[0]["reason"]
            .as_str()
            .expect("a reason")
            .contains("Connection refused")
    );
}

#[test]
fn an_agent_killed_while_it_journals_leaves_whole_lines() {
    let run = Run::start(Vec::new());
    let config_path = run.session.join("config.json");
    let mut config: Value =
        serde_json::from_slice(&std::fs::read(&config_path).expect("read the config"))
            .expect("a JSON config");
    config["api_base"] = json!(REFUSING_API_BASE);
    std::fs::write(&config_path, config.to_string()).expect("write the config");
    let journal_path = run.session.join("journal.jsonl");
    let lines =
        || std::fs::read_to_string(&journal_path).map_or(0, |journal| journal.lines().count());
    for _ in 0..KILLS_WHILE_JOURNALING {
        let before = lines();
        let mut agent = run.agent().spawn().expect("start the agent");
        wait_for("further retries", || lines() > before + RETRIES as usize);
        agent.kill().expect("kill the agent");
        agent.wait().expect("wait for the agent");
        let written = std::fs::read_to_string(&journal_path).expect("read the journal");
        assert!(written.ends_with('\n'), "the journal ends in half a line");
    }
    assert!(run.journal().iter().all(|event| event["event"] == "retry"));
}

#[test]
fn a_journal_left_without_a_line_end_gets_one_before_the_next_event() {
    let run = Run::start(vec![stream(&[message("Done.")])]);
    let journal_path = run.session.join("journal.jsonl");
    let torn = r#"{"event":"retry","retry":1,"reas"#;
    std::fs::write(&journal_path, format!("{{\"event\":\"tool\"}}\n{torn}"))
        .expect("write a torn journal");
    run.run_to_reply();
    let written = std::fs::read_to_string(&journal_path).expect("read the journal");
    let lines: Vec<&str> = written.lines().collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[1], torn);
    for (line, event) in [(lines[2], "model"), (lines[3], "end")] {
        let line: Value = serde_json::from_str(line).expect("a JSON journal line");
        assert_eq!(line["event"], event);
    }
    assert!(written.ends_with('\n'));
}

#[test]
fn lost_connections_do_not_use_up_the_retries_of_server_errors() {
    let mut answers = vec![Answer::Hangup, half()];
    for _ in 0..RETRIES {
        answers.push(Answer::Status(
            500,
            json!({ "error": { "message": "broken" } }),
        ));
    }
    answers.push(Answer::Hangup);
    answers.push(stream(&[message("Done.")]));
    let run = Run::start(answers);
    run.run_to_reply();
    assert_eq!(run.fake.requests().len(), RETRIES as usize + 4);
    assert_eq!(run.journal()[RETRIES as usize + 2]["retry"], RETRIES + 3);
}

#[test]
fn server_errors_among_lost_connections_stop_at_the_configured_count() {
    let mut answers = vec![Answer::Hangup, half()];
    for _ in 0..=RETRIES {
        answers.push(Answer::Status(
            500,
            json!({ "error": { "message": "broken" } }),
        ));
    }
    let run = Run::start(answers);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("gave up after 4 retries"));
    assert_eq!(run.fake.requests().len(), RETRIES as usize + 3);
    let journal = run.journal();
    assert_eq!(journal.len(), RETRIES as usize + 3);
    assert_eq!(journal[RETRIES as usize + 2]["reason"], "failed");
}

#[test]
fn a_reply_cut_off_keeps_its_complete_items_and_the_run_goes_on() {
    let reasoning = json!({
        "type": "reasoning",
        "id": "rs_1",
        "summary": [],
        "encrypted_content": "sealed",
    });
    let mut said = message("The first half is done.");
    said["status"] = json!("completed");
    let mut unfinished = message("The second ha");
    unfinished["status"] = json!("incomplete");
    let details = json!({ "reason": "max_output_tokens" });
    let run = Run::start(vec![
        cut_off(&[reasoning.clone(), said.clone(), unfinished], &details),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(
        inputs[1],
        vec![
            user(TASK),
            sent(reasoning),
            sent(said),
            user(r#"[agent] the model's reply was cut off: {"reason":"max_output_tokens"}"#),
        ]
    );
    assert_eq!(run.events(), ["model", "model", "end"]);
    let journal = run.journal();
    assert_eq!(journal[0]["incomplete"], details);
    assert!(journal[1].get("incomplete").is_none());
}

#[test]
fn a_reply_cut_off_for_another_reason_shows_the_reason() {
    let details = json!({ "reason": "content_filter" });
    let run = Run::start(vec![cut_off(&[], &details), stream(&[message("Done.")])]);
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(
        inputs[1][1],
        user(r#"[agent] the model's reply was cut off: {"reason":"content_filter"}"#)
    );
    assert_eq!(inputs[1].len(), 2);
    assert_eq!(run.events(), ["model", "model", "end"]);
}

#[test]
fn a_function_call_cut_off_is_neither_kept_nor_run() {
    let reasoning = json!({
        "type": "reasoning",
        "id": "rs_1",
        "summary": [],
        "encrypted_content": "sealed",
    });
    let mut unfinished = call("c1", "touch ran");
    unfinished["arguments"] = json!(r#"{"command":"touch ran"#);
    unfinished["status"] = json!("incomplete");
    let details = json!({ "reason": "max_output_tokens" });
    let run = Run::start(vec![
        cut_off(&[reasoning, unfinished], &details),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1].len(), 2);
    assert_eq!(
        inputs[1][1],
        user(r#"[agent] the model's reply was cut off: {"reason":"max_output_tokens"}"#)
    );
    assert!(!run.workdir.join("ran").exists());
    assert_eq!(run.events(), ["model", "model", "end"]);
    assert!(
        run.transcript().iter().all(|item| {
            item["type"] != "function_call" && item["type"] != "function_call_output"
        })
    );
}

#[test]
fn a_complete_call_in_a_reply_cut_off_is_run_and_answered() {
    let complete = call("c1", "touch ran");
    let details = json!({ "reason": "max_output_tokens" });
    let run = Run::start(vec![
        cut_off(std::slice::from_ref(&complete), &details),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let input = &run.inputs()[1];
    assert_eq!(input.len(), 4);
    assert_eq!(input[1], sent(complete));
    assert_eq!(input[2]["call_id"], "c1");
    assert!(output(&input[2]).starts_with("[exit 0, "));
    assert!(text(&input[3]).starts_with("[agent] the model's reply was cut off: "));
    assert!(run.workdir.join("ran").exists());
    assert_eq!(run.events(), ["model", "tool", "model", "end"]);
}

#[test]
fn a_model_call_that_stalls_is_cut_and_retried() {
    let run = Run::start_with(
        vec![half_stalled(), stream(&[message("Done.")])],
        LOGIN_LIFETIME_SECONDS,
        1,
    );
    run.run_to_reply();
    assert_eq!(run.fake.requests().len(), 2);
    assert_eq!(run.result(), "Done.");
    assert_eq!(run.events(), ["retry", "model", "end"]);
    assert_eq!(run.transcript(), vec![user(TASK), sent(message("Done."))]);
}

#[test]
fn model_calls_that_stall_stop_at_the_configured_count() {
    let answers = (0..=RETRIES).map(|_| half_stalled()).collect();
    let run = Run::start_with(answers, LOGIN_LIFETIME_SECONDS, 1);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    let printed = String::from_utf8_lossy(&output.stderr);
    assert!(
        printed.contains("gave up after 4 retries: the stream broke: timeout: "),
        "{printed}"
    );
    assert_eq!(run.fake.requests().len(), RETRIES as usize + 1);
    assert_eq!(run.journal()[RETRIES as usize]["reason"], "failed");
}

#[test]
fn a_completed_reply_without_usage_ends_the_run() {
    let run = Run::start(vec![Answer::Stream(vec![
        json!({ "type": "response.output_item.done", "item": message("Done.") }),
        json!({ "type": "response.completed", "response": {} }),
    ])]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(run.events(), ["end"]);
}

#[test]
fn retries_stop_at_the_configured_count() {
    let answers = (0..=RETRIES)
        .map(|_| Answer::Status(500, json!({ "error": { "message": "broken" } })))
        .collect();
    let run = Run::start(answers);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("gave up after 4 retries"));
    assert_eq!(run.fake.requests().len(), 5);
    let journal = run.journal();
    assert_eq!(journal.len(), 5);
    assert_eq!(journal[4]["reason"], "failed");
}

#[test]
fn a_rejected_request_without_an_edit_ends_the_run() {
    let run = Run::start(vec![Answer::Status(
        400,
        json!({ "error": { "message": "unknown model" } }),
    )]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown model"));
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(run.transcript(), vec![user(TASK)]);
}

fn trace(output: &Output) -> Vec<Value> {
    let printed = String::from_utf8(output.stdout.clone()).expect("UTF-8 standard output");
    assert!(printed.is_empty() || printed.ends_with('\n'));
    printed
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON trace line"))
        .collect()
}

fn traced_inputs(lines: &[Value]) -> Vec<Vec<Value>> {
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

#[test]
fn the_trace_on_standard_output_rebuilds_every_answered_request() {
    let first = call("c1", "echo one");
    let second = call("c2", "echo two");
    let third = call("c3", "echo three");
    let details = json!({ "reason": "max_output_tokens" });
    let run = Run::start(vec![
        stream(&[reasoning(), first.clone()]),
        overflowing(std::slice::from_ref(&second)),
        stream(std::slice::from_ref(&third)),
        Answer::Status(400, json!({ "error": { "message": "not an item" } })),
        cut_off(&[message("Half.")], &details),
        stream(&[message("Done.")]),
        stream(&[message("Done again.")]),
    ]);
    let finished = run.run();
    assert!(finished.status.success());
    assert!(finished.stderr.is_empty());
    let lines = trace(&finished);
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 6);
    let answered = [0, 1, 2, 4, 5].map(|request| inputs[request].clone());
    assert_eq!(traced_inputs(&lines), answered);
    let afresh: Vec<&Value> = lines.iter().map(|line| &line["afresh"]).collect();
    assert_eq!(afresh, [true, false, true, false, false]);
    assert_eq!(lines[1]["input"].as_array().expect("an input").len(), 3);
    assert_eq!(inputs[2][1], started_again(&run, 2));
    assert_eq!(output(&inputs[4][3]), ROLLBACK_OUTPUT_STUB);
    let turns: Vec<&Value> = lines.iter().map(|line| &line["turn"]).collect();
    assert_eq!(turns, [1, 2, 3, 4, 5]);
    assert_eq!(lines[0]["output"], json!([sent(reasoning()), sent(first)]));
    assert_eq!(lines[3]["output"], json!([sent(message("Half."))]));
    assert_eq!(lines[3]["incomplete"], details);
    assert!(lines[4].get("incomplete").is_none());
    assert_eq!(
        lines[4]["usage"],
        json!({ "input_tokens": 100, "cached_input_tokens": 40, "output_tokens": 10 })
    );
    assert!(lines[4]["at"].is_u64());
    let transcript = run.transcript();
    let again = run.run();
    assert!(again.status.success());
    let lines = trace(&again);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["afresh"], true);
    assert_eq!(lines[0]["turn"], 6);
    assert_eq!(lines[0]["input"], json!(transcript));
    assert_eq!(traced_inputs(&lines), [run.inputs()[6].clone()]);
    assert_eq!(lines[0]["output"], json!([sent(message("Done again."))]));
}

#[test]
fn a_failed_run_prints_no_trace_and_its_error_on_standard_error() {
    let run = Run::start(vec![Answer::Status(
        400,
        json!({ "error": { "message": "unknown model" } }),
    )]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown model"));
}

fn stream_using(items: &[Value], input_tokens: u64, output_tokens: u64) -> Answer {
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

fn overflowing(items: &[Value]) -> Answer {
    stream_using(items, NEAR_WINDOW_INPUT_TOKENS, OVERFLOWING_OUTPUT_TOKENS)
}

fn kept_transcript_path(run: &Run, turn: u64) -> PathBuf {
    run.session
        .canonicalize()
        .expect("resolve the session")
        .join(format!("transcripts/{turn}.json"))
}

fn kept_transcript(run: &Run, turn: u64) -> Vec<Value> {
    let text =
        std::fs::read_to_string(kept_transcript_path(run, turn)).expect("read a kept transcript");
    serde_json::from_str::<Value>(&text).expect("a JSON transcript")["items"]
        .as_array()
        .expect("the items")
        .clone()
}

fn kept_transcripts(run: &Run) -> Vec<String> {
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

fn started_again(run: &Run, turn: u64) -> Value {
    user(&format!(
        "[agent] the context was {} tokens, over the window of {WINDOW_TOKENS}: the transcript was started again from the task. The transcript until then is the file {}. Files are untouched.",
        NEAR_WINDOW_INPUT_TOKENS + OVERFLOWING_OUTPUT_TOKENS,
        kept_transcript_path(run, turn).display()
    ))
}

#[test]
fn a_reply_over_the_window_starts_the_transcript_again_from_the_task() {
    let first = call(
        "c1",
        "echo one > note; cat \"$SMENOS_SESSION/transcript.json\" > before",
    );
    let run = Run::start(vec![
        overflowing(std::slice::from_ref(&first)),
        stream(&[message("Done.")]),
    ]);
    let finished = run.run();
    assert!(finished.status.success());
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1], vec![user(TASK), started_again(&run, 1)]);
    let kept = kept_transcript(&run, 1);
    assert_eq!(kept.len(), 3);
    assert_eq!(kept[0], user(TASK));
    assert_eq!(kept[1], sent(first));
    assert!(output(&kept[2]).starts_with("[exit 0, "));
    let before = std::fs::read_to_string(run.workdir.join("before")).expect("the transcript");
    let whole = std::fs::read_to_string(kept_transcript_path(&run, 1)).expect("the kept file");
    assert!(whole.starts_with(before.trim_end_matches("\n]}\n")));
    assert_eq!(
        std::fs::read_to_string(run.workdir.join("note")).expect("the note"),
        "one\n"
    );
    assert_eq!(run.events(), ["model", "tool", "overflow", "model", "end"]);
    let event = &run.journal()[2];
    assert_eq!(event["turn"], 1);
    assert_eq!(event["context_tokens"], 4010);
    assert_eq!(event["kept"], "transcripts/1.json");
    assert!(event["at"].is_u64());
    let transcript = run.transcript();
    assert_eq!(transcript[..2], inputs[1][..]);
    assert_eq!(transcript[2], sent(message("Done.")));
    assert_eq!(transcript.len(), 3);
    assert!(!run.session.join("state/accepted.json").exists());
    let lines = trace(&finished);
    assert_eq!(traced_inputs(&lines), inputs);
}

#[test]
fn an_overflowing_turn_that_writes_transcript_json_still_starts_again() {
    let edit = call("c1", "cp edited.json \"$SMENOS_SESSION/transcript.json\"");
    let run = Run::start(vec![
        overflowing(std::slice::from_ref(&edit)),
        stream(&[message("Done.")]),
    ]);
    let edited = json!({ "items": [user("A shorter task.")] });
    std::fs::write(run.workdir.join("edited.json"), edited.to_string()).expect("write the edit");
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1], vec![user(TASK), started_again(&run, 1)]);
    assert_eq!(kept_transcripts(&run), ["1.json"]);
    let kept = kept_transcript(&run, 1);
    assert_eq!(kept.len(), 3);
    assert_eq!(kept[0], user(TASK));
    assert_eq!(kept[1], sent(edit));
    assert!(output(&kept[2]).starts_with("[exit 0, "));
    assert_eq!(run.events(), ["model", "tool", "overflow", "model", "end"]);
}

#[test]
fn a_first_request_over_the_window_ends_the_agent_as_failed() {
    let over = || {
        stream_using(
            &[call("c1", "echo one > note")],
            OVER_WINDOW_INPUT_TOKENS,
            OVERFLOWING_OUTPUT_TOKENS,
        )
    };
    let run = Run::start(vec![over(), over()]);
    for requests in 1..=2 {
        let output = run.run();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "agent: the first request of the transcript had 4001 input tokens, over the window of 4000, and there is nothing to drop: raise context_window_tokens or shorten the task\n"
        );
        assert_eq!(run.fake.requests().len(), requests);
        assert_eq!(run.transcript(), vec![user(TASK)]);
    }
    assert!(!run.workdir.join("note").exists());
    assert!(kept_transcripts(&run).is_empty());
    assert_eq!(run.events(), ["model", "end", "model", "end"]);
    let journal = run.journal();
    assert_eq!(journal[0]["input_tokens"], 4001);
    assert_eq!(journal[1]["reason"], "failed");
    assert_eq!(journal[2]["turn"], 2);
}

#[test]
fn a_restarted_transcript_whose_first_request_is_over_the_window_is_not_started_again() {
    let run = Run::start(vec![
        overflowing(&[call("c1", "echo one")]),
        stream_using(
            &[call("c2", "echo two > note")],
            OVER_WINDOW_INPUT_TOKENS,
            OVERFLOWING_OUTPUT_TOKENS,
        ),
    ]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("4001 input tokens"));
    assert_eq!(run.fake.requests().len(), 2);
    assert!(!run.workdir.join("note").exists());
    assert_eq!(kept_transcripts(&run), ["1.json"]);
    assert_eq!(run.transcript(), vec![user(TASK), started_again(&run, 1)]);
    assert_eq!(run.events(), ["model", "tool", "overflow", "model", "end"]);
}

#[test]
fn a_last_reply_over_the_window_is_saved_and_the_next_run_gets_the_restarted_transcript() {
    let run = Run::start(vec![
        overflowing(&[message("Done.")]),
        stream(&[message("Done again.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(run.transcript(), vec![user(TASK), started_again(&run, 1)]);
    assert_eq!(kept_transcript(&run, 1)[1], sent(message("Done.")));
    std::fs::write(run.session.join("inbox/next.md"), "Go on.").expect("write an inbox file");
    run.run_to_reply();
    assert_eq!(run.result(), "Done again.");
    assert_eq!(
        run.inputs()[1],
        vec![user(TASK), started_again(&run, 1), user("Go on.")]
    );
    assert_eq!(run.events(), ["model", "overflow", "end", "model", "end"]);
}

#[test]
fn a_restarted_transcript_has_the_task_as_it_is_then() {
    let run = Run::start(vec![
        overflowing(&[call(
            "c1",
            "printf 'Count the lines.\\n' > \"$SMENOS_SESSION/task.md\"",
        )]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs[0], vec![user(TASK)]);
    assert_eq!(
        inputs[1],
        vec![user("Count the lines.\n"), started_again(&run, 1)]
    );
    assert_eq!(kept_transcript(&run, 1)[0], user(TASK));
}

#[test]
fn two_overflows_in_one_session_keep_two_transcripts() {
    let second = call("c2", "echo two");
    let run = Run::start(vec![
        overflowing(&[call("c1", "echo one")]),
        overflowing(std::slice::from_ref(&second)),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs[1], vec![user(TASK), started_again(&run, 1)]);
    assert_eq!(inputs[2], vec![user(TASK), started_again(&run, 2)]);
    assert_eq!(kept_transcripts(&run), ["1.json", "2.json"]);
    assert_eq!(kept_transcript(&run, 1).len(), 3);
    let kept = kept_transcript(&run, 2);
    assert_eq!(kept.len(), 4);
    assert_eq!(kept[..2], inputs[1][..]);
    assert_eq!(kept[2], sent(second));
    let overflows: Vec<Value> = run
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "overflow")
        .map(|event| event["kept"].clone())
        .collect();
    assert_eq!(overflows, ["transcripts/1.json", "transcripts/2.json"]);
}

fn anthropic_user(text: &str) -> Value {
    json!({ "role": "user", "content": [{ "type": "text", "text": text }] })
}

fn anthropic_stream(events: Vec<Value>) -> Answer {
    Answer::Stream(events)
}

fn anthropic_reply_events(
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

fn start_anthropic(answers: Vec<Answer>, login: Value) -> Run {
    let run = Run::start(answers);
    let path = run.session.join("config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).expect("read the config"))
        .expect("a JSON config");
    config
        .as_object_mut()
        .expect("config object")
        .remove("auth_base");
    config["provider"] = json!("anthropic");
    config["model"] = json!("claude-opus-5-5");
    config["max_output_tokens"] = json!(16384);
    std::fs::write(&path, config.to_string()).expect("write the config");
    std::fs::write(run.root.join("auth.json"), login.to_string()).expect("write anthropic login");
    run
}

#[test]
fn anthropic_api_key_runs_tools_preserves_thinking_and_counts_usage() {
    let thinking = json!({
        "type": "thinking",
        "thinking": "Let me count the files.",
        "signature": "sig-123",
    });
    let tool = json!({
        "type": "tool_use",
        "id": "toolu_1",
        "name": "bash",
        "input": { "command": "printf 'hello\\n'" },
    });
    let run = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[thinking.clone(), tool.clone()],
                "tool_use",
                50,
                30,
                120,
                40,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Counted." })],
                "end_turn",
                10,
                20,
                200,
                15,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = run.run();
    assert!(
        output.status.success(),
        "agent failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(run.result(), "Counted.");
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/messages");
    assert_eq!(requests[0].header("x-api-key"), "sk-ant-api03-fixture");
    assert_eq!(requests[0].header("anthropic-version"), "2023-06-01");
    assert!(
        !requests[0]
            .headers
            .iter()
            .any(|(key, _)| matches!(key.as_str(), "authorization" | "anthropic-beta" | "x-app"))
    );
    let first_body = requests[0].json();
    assert_eq!(first_body["model"], "claude-opus-5-5");
    assert_eq!(first_body["max_tokens"], 16384);
    assert_eq!(
        first_body["system"],
        json!([{ "type": "text", "text": PROMPT }])
    );
    assert_eq!(first_body["thinking"], json!({ "type": "adaptive" }));
    assert_eq!(first_body["output_config"], json!({ "effort": "high" }));
    assert_eq!(
        first_body["tool_choice"],
        json!({ "type": "auto", "disable_parallel_tool_use": true })
    );
    assert_eq!(first_body["cache_control"], json!({ "type": "ephemeral" }));
    assert_eq!(first_body["stream"], true);
    assert_eq!(first_body["messages"], json!([anthropic_user(TASK)]));
    let second_messages = requests[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second_messages.len(), 3);
    assert_eq!(
        second_messages[1],
        json!({ "role": "assistant", "content": [thinking, tool] })
    );
    assert_eq!(second_messages[2]["role"], "user");
    let merged = second_messages[2]["content"]
        .as_array()
        .expect("merged user blocks");
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0]["type"], "tool_result");
    assert_eq!(merged[0]["tool_use_id"], "toolu_1");
    assert!(
        merged[0]["content"]
            .as_str()
            .expect("tool output")
            .starts_with("hello\n[exit 0, ")
    );
    let journal = run.journal();
    assert_eq!(journal[0]["event"], "model");
    assert_eq!(journal[0]["input_tokens"], 200);
    assert_eq!(journal[0]["cached_input_tokens"], 120);
    assert_eq!(journal[0]["output_tokens"], 40);
    assert_eq!(journal[2]["event"], "model");
    assert_eq!(journal[2]["input_tokens"], 230);
    assert_eq!(journal[2]["cached_input_tokens"], 200);
    assert_eq!(journal[2]["output_tokens"], 15);
    let mut printed = output.stdout;
    printed.extend(output.stderr);
    printed.extend(std::fs::read(run.session.join("journal.jsonl")).expect("journal"));
    let printed = String::from_utf8(printed).expect("UTF-8");
    assert!(!printed.contains("sk-ant-api03-fixture"));
}

#[test]
fn anthropic_reasoning_effort_off_disables_thinking() {
    for effort in ["none", "off"] {
        let run = start_anthropic(
            vec![anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Done." })],
                "end_turn",
                20,
                0,
                0,
                5,
            ))],
            json!({ "api_key": "sk-ant-api03-fixture" }),
        );
        run.config_set("reasoning_effort", json!(effort));
        run.run_to_reply();
        let body = run.fake.requests()[0].json();
        assert_eq!(body["thinking"], json!({ "type": "disabled" }));
        assert!(body.get("output_config").is_none());
    }
}

#[test]
fn anthropic_auth_errors_and_expired_token_fail_fast() {
    for status in [401, 403] {
        let api_run = start_anthropic(
            vec![Answer::Status(
                status,
                json!({ "type": "error", "error": { "type": "authentication_error", "message": "Invalid key" } }),
            )],
            json!({ "api_key": "sk-ant-api03-bad" }),
        );
        let output = api_run.run();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(api_run.fake.requests().len(), 1);
        assert!(String::from_utf8_lossy(&output.stderr).contains(&format!("answered {status}")));
    }

    let expired_key = start_anthropic(
        vec![],
        json!({ "api_key": "sk-ant-api03-old", "expires_at": 1 }),
    );
    let output = expired_key.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(expired_key.fake.requests().is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("has expired"));
}

#[test]
fn anthropic_usage_limit_402_exits_3_while_429_retries() {
    let transient = start_anthropic(
        vec![
            Answer::Status(
                429,
                json!({ "type": "error", "error": { "type": "rate_limit_error", "message": "Per-minute limit" } }),
            ),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Retried." })],
                "end_turn",
                10,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    transient.run_to_reply();
    assert_eq!(transient.result(), "Retried.");
    assert_eq!(transient.events(), ["retry", "model", "end"]);

    let limited = start_anthropic(
        vec![Answer::Status(
            402,
            json!({
                "type": "error",
                "error": {
                    "type": "billing_error",
                    "message": "Usage limit reached.",
                },
            }),
        )],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = limited.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Usage limit reached."));
    assert_eq!(limited.fake.requests().len(), 1);
    let journal = limited.journal();
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "usage_limit");
}

#[test]
fn anthropic_truncated_reply_drops_incomplete_tool_use_and_continues() {
    let truncated = vec![
        json!({
            "type": "message_start",
            "message": {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [],
                "usage": { "input_tokens": 20, "output_tokens": 1 },
            },
        }),
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "text", "text": "" },
        }),
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "text_delta", "text": "Partial answer." },
        }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": { "type": "tool_use", "id": "toolu_cut", "name": "bash", "input": {} },
        }),
        json!({
            "type": "content_block_delta",
            "index": 1,
            "delta": { "type": "input_json_delta", "partial_json": "{\"command\":\"touch ran" },
        }),
        json!({ "type": "content_block_stop", "index": 1 }),
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": "max_tokens" },
            "usage": { "output_tokens": 50 },
        }),
        json!({ "type": "message_stop" }),
    ];
    let run = start_anthropic(
        vec![
            anthropic_stream(truncated),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Finished." })],
                "end_turn",
                30,
                0,
                20,
                10,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Finished.");
    assert!(!run.workdir.join("ran").exists());
    let second = run.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(
        second[1],
        json!({ "role": "assistant", "content": [{ "type": "text", "text": "Partial answer." }] })
    );
    assert!(
        second[2]["content"][0]["text"]
            .as_str()
            .expect("cutoff")
            .contains("[agent] the model's reply was cut off: {\"reason\":\"max_tokens\"}")
    );
}

#[test]
fn anthropic_ignores_bash_transcript_edits_and_resumes_interrupted_call() {
    let edit_call = json!({
        "type": "tool_use",
        "id": "toolu_edit",
        "name": "bash",
        "input": { "command": "cp edited.json \"$SMENOS_SESSION/transcript.json\"" },
    });
    let run = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                std::slice::from_ref(&edit_call),
                "tool_use",
                20,
                0,
                0,
                10,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Done." })],
                "end_turn",
                20,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let edited = json!({
        "items": [
            anthropic_user("Summary."),
        ]
    });
    std::fs::write(run.workdir.join("edited.json"), edited.to_string()).expect("write edited");
    run.run_to_reply();
    let transcript = run.transcript();
    assert_eq!(transcript.len(), 4);
    assert_eq!(transcript[0], anthropic_user(TASK));
    assert_eq!(
        transcript[1],
        json!({ "role": "assistant", "content": [edit_call] })
    );
    assert_eq!(transcript[2]["content"][0]["tool_use_id"], "toolu_edit");
    assert_eq!(
        transcript[3],
        json!({ "role": "assistant", "content": [{ "type": "text", "text": "Done." }] })
    );
    assert_eq!(run.events(), ["model", "tool", "model", "end"]);
    assert!(!run.session.join("state/accepted.json").exists());

    let interrupted = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({
                    "type": "tool_use",
                    "id": "toolu_wait",
                    "name": "bash",
                    "input": { "command": WAITING_COMMAND },
                })],
                "tool_use",
                20,
                0,
                0,
                10,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Resumed." })],
                "end_turn",
                30,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let mut agent = interrupted.agent().spawn().expect("spawn");
    let pid = interrupted.wait_for_started();
    agent.kill().expect("kill");
    agent.wait().expect("wait");
    interrupted.release(&pid);
    interrupted.run_to_reply();
    assert_eq!(interrupted.result(), "Resumed.");
    let second = interrupted.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second[2]["content"][0]["type"], "tool_result");
    assert_eq!(second[2]["content"][0]["tool_use_id"], "toolu_wait");
    assert!(
        second[2]["content"][0]["content"]
            .as_str()
            .expect("lost note")
            .contains("the agent process stopped before this call finished")
    );
}

#[test]
fn anthropic_config_validation_and_provider_mismatch_are_rejected() {
    let with_auth_base = Run::start(vec![]);
    with_auth_base.config_set("provider", json!("anthropic"));
    with_auth_base.config_set("max_output_tokens", json!(4096));
    let output = with_auth_base.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("auth_base is only used with provider \"openai-responses\"")
    );

    let missing_max = start_anthropic(vec![], json!({ "api_key": "sk-ant-api03-fixture" }));
    let path = missing_max.session.join("config.json");
    let mut cfg: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
    cfg.as_object_mut()
        .expect("object")
        .remove("max_output_tokens");
    std::fs::write(&path, cfg.to_string()).expect("write");
    let output = missing_max.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("max_output_tokens is required for provider \"anthropic\"")
    );

    let zero_max = start_anthropic(vec![], json!({ "api_key": "sk-ant-api03-fixture" }));
    zero_max.config_set("max_output_tokens", json!(0));
    let output = zero_max.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("max_output_tokens is 0"));

    let switched = Run::start(vec![stream(&[message("First.")])]);
    switched.run_to_reply();
    let path = switched.session.join("config.json");
    let mut cfg: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
    cfg.as_object_mut().expect("object").remove("auth_base");
    cfg["provider"] = json!("anthropic");
    cfg["max_output_tokens"] = json!(4096);
    std::fs::write(&path, cfg.to_string()).expect("write");
    let output = switched.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("this session ran with provider"));
}

#[test]
fn anthropic_adversarial_stream_and_credential_edge_cases() {
    let null_signature_and_empty_text = vec![
        json!({
            "type": "message_start",
            "message": {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [],
                "usage": { "input_tokens": 20, "output_tokens": 1 },
            },
        }),
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "thinking", "thinking": null, "signature": null },
        }),
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "thinking_delta", "thinking": "Step 1." },
        }),
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "signature_delta", "signature": "sig-from-null" },
        }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": { "type": "text", "text": "" },
        }),
        json!({ "type": "content_block_stop", "index": 1 }),
        json!({
            "type": "content_block_start",
            "index": 2,
            "content_block": { "type": "tool_use", "id": "toolu_ok", "name": "bash", "input": {} },
        }),
        json!({
            "type": "content_block_delta",
            "index": 2,
            "delta": { "type": "input_json_delta", "partial_json": "{\"command\":\"echo ok\"}" },
        }),
        json!({ "type": "content_block_stop", "index": 2 }),
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": "tool_use" },
            "usage": { "output_tokens": 25 },
        }),
        json!({ "type": "message_stop" }),
    ];
    let run = start_anthropic(
        vec![
            anthropic_stream(null_signature_and_empty_text),
            Answer::Status(
                413,
                json!({ "type": "error", "error": { "type": "request_too_large", "message": "too large" } }),
            ),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Done." })],
                "end_turn",
                15,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    let second_messages = run.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(
        second_messages[1]["content"],
        json!([
            { "type": "thinking", "thinking": "Step 1.", "signature": "sig-from-null" },
            { "type": "tool_use", "id": "toolu_ok", "name": "bash", "input": { "command": "echo ok" } },
        ])
    );
    assert!(run.events().contains(&"rejected".to_owned()));

    let overflow_refresh = Run::start_expiring(
        vec![Answer::Status(
            200,
            json!({ "access_token": "fresh", "refresh_token": "r2", "expires_in": u64::MAX }),
        )],
        60,
    );
    let output = overflow_refresh.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("did not answer with access_token, refresh_token and expires_in")
    );

    let newline_token = start_anthropic(vec![], json!({ "api_key": "sk-ant-api03-fixture\n" }));
    let output = newline_token.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(newline_token.fake.requests().is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("has no valid non-empty string api_key")
    );

    let ro_run = start_anthropic(
        vec![Answer::Status(
            401,
            json!({ "type": "error", "error": { "type": "authentication_error", "message": "bad key" } }),
        )],
        json!({ "api_key": "sk-ant-api03-readonly" }),
    );
    let ro_dir = ro_run.root.join("ro-auth");
    std::fs::create_dir_all(&ro_dir).expect("create ro dir");
    let ro_file = ro_dir.join("claude.json");
    std::fs::write(&ro_file, r#"{"api_key":"sk-ant-api03-readonly"}"#).expect("write ro auth");
    ro_run.config_set("auth_file", json!(ro_file));
    std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o500)).expect("chmod 500");
    let output = ro_run.run();
    std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 700");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("answered 401"), "{stderr}");
    assert!(!stderr.contains("cannot lock"), "{stderr}");
}

#[test]
fn anthropic_pause_turn_continues_and_recovers() {
    let thinking = json!({
        "type": "thinking",
        "thinking": "Working through part one.",
        "signature": "sig-pause-1",
    });
    let partial = json!({ "type": "text", "text": "Partial draft." });
    let with_text = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[thinking.clone(), partial.clone()],
                "pause_turn",
                50,
                0,
                10,
                30,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Complete answer." })],
                "end_turn",
                60,
                0,
                20,
                15,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = with_text.run();
    assert!(
        output.status.success(),
        "agent failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(with_text.result(), "Complete answer.");
    let requests = with_text.fake.requests();
    assert_eq!(requests.len(), 2);
    let second_messages = requests[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second_messages.len(), 3);
    assert_eq!(
        second_messages[1],
        json!({ "role": "assistant", "content": [thinking, partial] })
    );
    assert!(
        second_messages[2]["content"][0]["text"]
            .as_str()
            .expect("pause notice")
            .contains("[agent] the model's reply was cut off: {\"reason\":\"pause_turn\"}")
    );
    let journal = with_text.journal();
    assert_eq!(with_text.events(), ["model", "model", "end"]);
    assert_eq!(journal[0]["incomplete"], json!({ "reason": "pause_turn" }));
    assert!(journal[1].get("incomplete").is_none());
    let traced = trace(&output);
    assert_eq!(traced.len(), 2);
    assert_eq!(traced[0]["incomplete"], json!({ "reason": "pause_turn" }));

    let thinking_only_pause = json!({
        "type": "thinking",
        "thinking": "Paused before emitting text.",
        "signature": "sig-pause-2",
    });
    let empty_pause = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                std::slice::from_ref(&thinking_only_pause),
                "pause_turn",
                40,
                0,
                0,
                25,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Resumed after pause." })],
                "end_turn",
                50,
                0,
                0,
                10,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    empty_pause.run_to_reply();
    assert_eq!(empty_pause.result(), "Resumed after pause.");
    let second_messages = empty_pause.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second_messages.len(), 1);
    assert_eq!(second_messages[0]["role"], "user");
    let merged = second_messages[0]["content"]
        .as_array()
        .expect("merged user blocks");
    assert!(merged.iter().any(|block| {
        block["text"]
            .as_str()
            .is_some_and(|t| t.contains("pause_turn"))
    }));
    assert_eq!(empty_pause.journal()[0]["output_tokens"], 25);

    let exhausted = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                std::slice::from_ref(&thinking_only_pause),
                "pause_turn",
                40,
                0,
                0,
                25,
            )),
            anthropic_stream(anthropic_reply_events(
                std::slice::from_ref(&thinking_only_pause),
                "pause_turn",
                45,
                0,
                0,
                25,
            )),
            anthropic_stream(anthropic_reply_events(
                std::slice::from_ref(&thinking_only_pause),
                "pause_turn",
                50,
                0,
                0,
                25,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    exhausted.config_set("retries", json!(2));
    let output = exhausted.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(!exhausted.session.join("result.md").exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 2 retries"), "{stderr}");
    assert!(stderr.contains("pause_turn"), "{stderr}");
    assert_eq!(exhausted.fake.requests().len(), 3);
    assert_eq!(exhausted.events(), ["model", "model", "model", "end"]);
    assert_eq!(exhausted.journal()[3]["reason"], "failed");
}

#[test]
fn anthropic_turn_one_empty_reply_retries_and_fails_when_exhausted() {
    let recovered = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(&[], "end_turn", 30, 0, 0, 0)),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Recovered on turn 2." })],
                "end_turn",
                35,
                0,
                20,
                12,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    recovered.run_to_reply();
    assert_eq!(recovered.result(), "Recovered on turn 2.");
    assert_eq!(recovered.fake.requests().len(), 2);
    let second_messages = recovered.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second_messages.len(), 1);
    assert_eq!(second_messages[0]["role"], "user");
    let merged = second_messages[0]["content"]
        .as_array()
        .expect("merged user blocks");
    assert!(merged.iter().any(|block| {
        block["text"]
            .as_str()
            .is_some_and(|t| t.contains("no text or tool call"))
    }));
    let journal = recovered.journal();
    assert_eq!(recovered.events(), ["model", "model", "end"]);
    assert_eq!(journal[0]["input_tokens"], 30);
    assert_eq!(journal[0]["output_tokens"], 0);
    assert!(journal[0].get("incomplete").is_none());

    let exhausted = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(&[], "end_turn", 30, 0, 0, 0)),
            anthropic_stream(anthropic_reply_events(&[], "end_turn", 35, 0, 0, 0)),
            anthropic_stream(anthropic_reply_events(&[], "end_turn", 40, 0, 0, 0)),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    exhausted.config_set("retries", json!(2));
    let output = exhausted.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(!exhausted.session.join("result.md").exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 2 retries"), "{stderr}");
    assert!(stderr.contains("no text or tool call"), "{stderr}");
    assert_eq!(exhausted.fake.requests().len(), 3);
    assert_eq!(exhausted.events(), ["model", "model", "model", "end"]);
    assert_eq!(exhausted.journal()[3]["reason"], "failed");

    let zero_retries = start_anthropic(
        vec![anthropic_stream(anthropic_reply_events(
            &[],
            "end_turn",
            30,
            0,
            0,
            0,
        ))],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    zero_retries.config_set("retries", json!(0));
    let output = zero_retries.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(!zero_retries.session.join("result.md").exists());
    assert_eq!(zero_retries.fake.requests().len(), 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 0 retries"), "{stderr}");
}

#[test]
fn anthropic_mid_run_thinking_only_reply_continues_without_empty_exit() {
    let tool_one = json!({
        "type": "tool_use",
        "id": "toolu_1",
        "name": "bash",
        "input": { "command": "echo first" },
    });
    let tool_two = json!({
        "type": "tool_use",
        "id": "toolu_2",
        "name": "bash",
        "input": { "command": "echo second" },
    });
    let run = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[
                    json!({ "type": "thinking", "thinking": "Run first check.", "signature": "sig-1" }),
                    tool_one,
                ],
                "tool_use",
                40,
                0,
                0,
                30,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({
                    "type": "thinking",
                    "thinking": "Long internal reasoning without text or tool call.",
                    "signature": "sig-2",
                })],
                "end_turn",
                60,
                0,
                20,
                250,
            )),
            anthropic_stream(anthropic_reply_events(
                &[
                    json!({ "type": "thinking", "thinking": "Whitespace only.", "signature": "sig-3" }),
                    json!({ "type": "text", "text": "   \n\t " }),
                ],
                "end_turn",
                70,
                0,
                20,
                80,
            )),
            anthropic_stream(anthropic_reply_events(
                &[
                    json!({ "type": "thinking", "thinking": "Now call bash.", "signature": "sig-4" }),
                    tool_two,
                ],
                "tool_use",
                80,
                0,
                20,
                35,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "redacted_thinking", "data": "opaque-block" })],
                "end_turn",
                90,
                0,
                20,
                120,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "All done." })],
                "end_turn",
                100,
                0,
                20,
                15,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    run.config_set("retries", json!(2));
    run.run_to_reply();
    assert_eq!(run.result(), "All done.");
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 6);
    let after_thinking = requests[2].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(after_thinking.len(), 3);
    assert_eq!(after_thinking[2]["role"], "user");
    assert!(
        after_thinking[2]["content"]
            .as_array()
            .expect("user blocks")
            .iter()
            .any(|block| {
                block["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("no text or tool call"))
            })
    );
    let after_whitespace = requests[3].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(after_whitespace.len(), 3);
    let after_redacted = requests[5].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(after_redacted.len(), 5);
    assert_eq!(after_redacted[4]["role"], "user");
    let journal = run.journal();
    assert_eq!(
        run.events(),
        [
            "model", "tool", "model", "model", "model", "tool", "model", "model", "end"
        ]
    );
    assert_eq!(journal[2]["output_tokens"], 250);
    assert_eq!(journal[3]["output_tokens"], 80);
    assert_eq!(journal[6]["output_tokens"], 120);
    assert_eq!(journal[8]["reason"], "reply");
}

#[test]
fn anthropic_tool_use_stop_reason_without_tool_block_retries() {
    let run = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "About to call tool" })],
                "tool_use",
                20,
                0,
                0,
                10,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Finished." })],
                "end_turn",
                20,
                0,
                0,
                10,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Finished.");
    assert_eq!(run.events(), ["retry", "model", "end"]);
}

fn openrouter_user(text: &str) -> Value {
    json!({ "role": "user", "content": text })
}

fn openrouter_sse(chunks: &[Value], comments: &[&str], done: bool) -> String {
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

fn openrouter_text_reply(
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

fn start_openrouter(answers: Vec<Answer>, login: Value) -> Run {
    let run = Run::start(answers);
    let path = run.session.join("config.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).expect("read the config"))
        .expect("a JSON config");
    config
        .as_object_mut()
        .expect("config object")
        .remove("auth_base");
    config["provider"] = json!("openrouter");
    config["model"] = json!("deepseek/deepseek-v1.4-flash-1017");
    std::fs::write(&path, config.to_string()).expect("write the config");
    std::fs::write(run.root.join("auth.json"), login.to_string()).expect("write openrouter login");
    run
}

#[test]
fn openrouter_api_key_runs_tools_preserves_reasoning_and_counts_usage() {
    let turn1 = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "reasoning": "Let me ",
                        "reasoning_content": "Check ",
                        "reasoning_details": [{
                            "type": "reasoning.text",
                            "text": "Step 1. ",
                            "format": "unknown",
                            "index": 0,
                        }],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "reasoning": "run bash.",
                        "reasoning_content": "output.",
                        "reasoning_details": [
                            {
                                "type": "reasoning.text",
                                "text": "Step 2.",
                                "signature": "sig-or-1",
                                "format": "unknown",
                                "index": 0,
                            },
                            {
                                "type": "reasoning.encrypted",
                                "data": "enc-blob",
                                "id": "rs_1",
                                "format": "openai-responses-v1",
                                "index": 1,
                            },
                        ],
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_or_1",
                            "type": "function",
                            "function": { "name": "ba", "arguments": "{\"command\":" },
                        }],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": { "name": "sh", "arguments": "\"printf 'hello\\\\n'\"}" },
                        }],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                "usage": null,
            }),
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [],
                "usage": {
                    "prompt_tokens": 200,
                    "prompt_tokens_details": { "cached_tokens": 120 },
                    "completion_tokens": 40,
                },
            }),
        ],
        &["OPENROUTER PROCESSING"],
        true,
    ));
    let turn2 = openrouter_text_reply("Counted.", 230, None, 15);
    let run = start_openrouter(vec![turn1, turn2], json!({ "api_key": "sk-or-v1-fixture" }));
    let ro_dir = run.root.join("ro-openrouter-auth");
    std::fs::create_dir_all(&ro_dir).expect("create ro dir");
    let ro_file = ro_dir.join("openrouter.json");
    std::fs::write(&ro_file, r#"{"api_key":"sk-or-v1-fixture"}"#).expect("write ro auth");
    run.config_set("auth_file", json!(ro_file));
    std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o500)).expect("chmod 500");
    let output = run.run();
    std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 700");
    assert!(
        output.status.success(),
        "agent failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(run.result(), "Counted.");
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/chat/completions");
    assert_eq!(
        requests[0].header("authorization"),
        "Bearer sk-or-v1-fixture"
    );
    let first_body = requests[0].json();
    assert_eq!(first_body["model"], "deepseek/deepseek-v1.4-flash-1017");
    assert_eq!(first_body["stream"], true);
    assert_eq!(
        first_body["stream_options"],
        json!({ "include_usage": true })
    );
    assert_eq!(first_body["reasoning"], json!({ "effort": "high" }));
    assert_eq!(first_body["parallel_tool_calls"], false);
    assert!(first_body.get("max_tokens").is_none());
    assert_eq!(first_body["tools"][0]["type"], "function");
    assert_eq!(first_body["tools"][0]["function"]["name"], "bash");
    assert_eq!(
        first_body["messages"],
        json!([
            { "role": "system", "content": PROMPT },
            openrouter_user(TASK),
        ])
    );
    let second_messages = requests[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second_messages.len(), 4);
    assert_eq!(
        second_messages[0],
        json!({ "role": "system", "content": PROMPT })
    );
    assert_eq!(second_messages[1], openrouter_user(TASK));
    assert_eq!(
        second_messages[2],
        json!({
            "role": "assistant",
            "content": null,
            "reasoning": "Let me run bash.",
            "reasoning_content": "Check output.",
            "reasoning_details": [
                {
                    "type": "reasoning.text",
                    "text": "Step 1. Step 2.",
                    "signature": "sig-or-1",
                    "format": "unknown",
                    "index": 0,
                },
                {
                    "type": "reasoning.encrypted",
                    "data": "enc-blob",
                    "id": "rs_1",
                    "format": "openai-responses-v1",
                    "index": 1,
                },
            ],
            "tool_calls": [{
                "id": "call_or_1",
                "type": "function",
                "function": {
                    "name": "bash",
                    "arguments": "{\"command\":\"printf 'hello\\\\n'\"}",
                },
            }],
        })
    );
    assert_eq!(second_messages[3]["role"], "tool");
    assert_eq!(second_messages[3]["tool_call_id"], "call_or_1");
    assert!(
        second_messages[3]["content"]
            .as_str()
            .expect("tool output")
            .starts_with("hello\n[exit 0, ")
    );
    let journal = run.journal();
    assert_eq!(journal[0]["event"], "model");
    assert_eq!(journal[0]["input_tokens"], 200);
    assert_eq!(journal[0]["cached_input_tokens"], 120);
    assert_eq!(journal[0]["output_tokens"], 40);
    assert_eq!(journal[2]["event"], "model");
    assert_eq!(journal[2]["input_tokens"], 230);
    assert_eq!(journal[2]["cached_input_tokens"], 0);
    assert_eq!(journal[2]["output_tokens"], 15);
    let mut printed = output.stdout;
    printed.extend(output.stderr);
    printed.extend(std::fs::read(run.session.join("journal.jsonl")).expect("journal"));
    let printed = String::from_utf8(printed).expect("UTF-8");
    assert!(!printed.contains("sk-or-v1-fixture"));
}

#[test]
fn openrouter_reasoning_effort_off_and_max_output_tokens() {
    for effort in ["none", "off"] {
        let run = start_openrouter(
            vec![openrouter_text_reply("Done.", 20, Some(0), 5)],
            json!({ "api_key": "sk-or-v1-fixture" }),
        );
        run.config_set("reasoning_effort", json!(effort));
        run.config_set("max_output_tokens", json!(8192));
        run.run_to_reply();
        let body = run.fake.requests()[0].json();
        assert_eq!(body["reasoning"], json!({ "effort": "none" }));
        assert_eq!(body["max_tokens"], 8192);
    }
}

#[test]
fn openrouter_error_classification_retries_rejections_and_usage_limit_402() {
    let limited = start_openrouter(
        vec![Answer::Status(
            402,
            json!({ "error": { "code": 402, "message": "Insufficient credits." } }),
        )],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = limited.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Insufficient credits."),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(limited.fake.requests().len(), 1);
    let journal = limited.journal();
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "usage_limit");

    let sse_error_chunk = openrouter_sse(
        &[json!({ "error": { "code": 502, "message": "Provider returned error" } })],
        &[],
        false,
    );
    let dropped_stream = openrouter_sse(
        &[json!({
            "id": "gen-drop",
            "choices": [{ "index": 0, "delta": { "content": "half" }, "finish_reason": null }],
        })],
        &[],
        false,
    );
    let retried = start_openrouter(
        vec![
            Answer::Status(429, json!({ "error": { "message": "Rate limited" } })),
            Answer::Status(503, json!({ "error": { "message": "Upstream down" } })),
            Answer::RawStream(sse_error_chunk),
            Answer::RawStream(dropped_stream),
            openrouter_text_reply("Recovered.", 25, Some(5), 7),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    retried.run_to_reply();
    assert_eq!(retried.result(), "Recovered.");
    assert_eq!(
        retried.events(),
        ["retry", "retry", "retry", "retry", "model", "end"]
    );

    let stalled = Run::start_with(
        vec![
            Answer::RawStall(openrouter_sse(
                &[json!({
                    "id": "gen-stall",
                    "choices": [{ "index": 0, "delta": { "content": "slow" }, "finish_reason": null }],
                })],
                &[],
                false,
            )),
            openrouter_text_reply("After stall.", 20, Some(0), 5),
        ],
        LOGIN_LIFETIME_SECONDS,
        1,
    );
    let path = stalled.session.join("config.json");
    let mut cfg: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
    cfg.as_object_mut().expect("obj").remove("auth_base");
    cfg["provider"] = json!("openrouter");
    std::fs::write(&path, cfg.to_string()).expect("write");
    std::fs::write(
        stalled.root.join("auth.json"),
        r#"{"api_key":"sk-or-v1-fixture"}"#,
    )
    .expect("write auth");
    stalled.run_to_reply();
    assert_eq!(stalled.result(), "After stall.");
    assert_eq!(stalled.events(), ["retry", "model", "end"]);

    for status in [400, 422] {
        let rejected = start_openrouter(
            vec![
                Answer::RawStream(openrouter_sse(
                    &[
                        json!({
                            "id": "gen-1",
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_1",
                                        "type": "function",
                                        "function": { "name": "bash", "arguments": "{\"command\":\"echo hi\"}" },
                                    }],
                                },
                                "finish_reason": null,
                            }],
                        }),
                        json!({
                            "id": "gen-1",
                            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                        }),
                        json!({
                            "id": "gen-1",
                            "choices": [],
                            "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
                        }),
                    ],
                    &[],
                    true,
                )),
                Answer::Status(
                    status,
                    json!({ "error": { "message": format!("bad {status}") } }),
                ),
                openrouter_text_reply("Fresh again.", 20, Some(0), 5),
            ],
            json!({ "api_key": "sk-or-v1-fixture" }),
        );
        rejected.run_to_reply();
        assert_eq!(rejected.result(), "Fresh again.");
        assert!(rejected.events().contains(&"rejected".to_owned()));
    }

    let sse_rejected = start_openrouter(
        vec![Answer::RawStream(openrouter_sse(
            &[json!({
                "error": {
                    "type": "invalid_request_error",
                    "message": "bad stream request",
                }
            })],
            &[],
            false,
        ))],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = sse_rejected.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(sse_rejected.fake.requests().len(), 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("the model API rejected the request"));

    let missing_usage = start_openrouter(
        vec![Answer::RawStream(openrouter_sse(
            &[json!({
                "id": "gen-no-usage",
                "choices": [{ "index": 0, "delta": { "content": "Hi" }, "finish_reason": "stop" }],
            })],
            &[],
            true,
        ))],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = missing_usage.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(missing_usage.fake.requests().len(), 1);

    for status in [401, 403] {
        let unauthorized = start_openrouter(
            vec![Answer::Status(
                status,
                json!({ "error": { "message": "Invalid API key" } }),
            )],
            json!({ "api_key": "sk-or-v1-bad" }),
        );
        let output = unauthorized.run();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(unauthorized.fake.requests().len(), 1);
    }

    let expired = start_openrouter(
        vec![],
        json!({ "api_key": "sk-or-v1-old", "expires_at": 1 }),
    );
    let output = expired.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(expired.fake.requests().is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("has expired"));

    let bad_key = start_openrouter(vec![], json!({ "api_key": "sk-or-v1-bad\n" }));
    let output = bad_key.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(bad_key.fake.requests().is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("has no valid non-empty string api_key")
    );
}

#[test]
fn openrouter_truncated_reply_drops_incomplete_tool_call_and_continues() {
    let truncated = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-cut",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "content": "Partial answer.",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_good",
                                "type": "function",
                                "function": { "name": "bash", "arguments": "{\"command\":\"touch ran_good\"}" },
                            },
                            {
                                "index": 1,
                                "id": "call_cut",
                                "type": "function",
                                "function": { "name": "bash", "arguments": "{\"command\":\"touch ran_bad" },
                            },
                        ],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-cut",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "length" }],
            }),
            json!({
                "id": "gen-cut",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 50 },
            }),
        ],
        &[],
        true,
    ));
    let only_cut_tool = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-cut-2",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "reasoning": "Thinking...",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_cut_2",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "{\"command\":\"touch never" },
                        }],
                    },
                    "finish_reason": "length",
                }],
            }),
            json!({
                "id": "gen-cut-2",
                "choices": [],
                "usage": { "prompt_tokens": 30, "completion_tokens": 20 },
            }),
        ],
        &[],
        true,
    ));
    let run = start_openrouter(
        vec![
            truncated,
            only_cut_tool,
            openrouter_text_reply("Finished.", 40, Some(10), 10),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Finished.");
    assert!(run.workdir.join("ran_good").exists());
    assert!(!run.workdir.join("ran_bad").exists());
    assert!(!run.workdir.join("never").exists());
    let second = run.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(
        second[2],
        json!({
            "role": "assistant",
            "content": "Partial answer.",
            "tool_calls": [{
                "id": "call_good",
                "type": "function",
                "function": { "name": "bash", "arguments": "{\"command\":\"touch ran_good\"}" },
            }],
        })
    );
    assert_eq!(second[3]["role"], "tool");
    assert_eq!(second[3]["tool_call_id"], "call_good");
    assert_eq!(
        second[4],
        openrouter_user("[agent] the model's reply was cut off: {\"reason\":\"length\"}")
    );
    let third = run.fake.requests()[2].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(third.len(), 6);
    assert_eq!(
        third[4],
        openrouter_user("[agent] the model's reply was cut off: {\"reason\":\"length\"}")
    );
    assert_eq!(
        third[5],
        openrouter_user("[agent] the model's reply was cut off: {\"reason\":\"length\"}")
    );
    let journal = run.journal();
    assert_eq!(journal[0]["incomplete"], json!({ "reason": "length" }));
}

#[test]
fn empty_and_cut_off_nothing_kept_replies_are_bounded_across_providers() {
    let openai_reasoning_only = Run::start(vec![
        stream(&[reasoning()]),
        stream(&[message("Recovered OpenAI.")]),
    ]);
    openai_reasoning_only.run_to_reply();
    assert_eq!(openai_reasoning_only.result(), "Recovered OpenAI.");
    let inputs = openai_reasoning_only.inputs();
    assert_eq!(inputs.len(), 2);
    assert!(inputs[1].iter().all(|item| item["type"] != "reasoning"));
    assert!(
        inputs[1]
            .iter()
            .any(|item| text(item).contains("no text or tool call"))
    );

    let details = json!({ "reason": "max_output_tokens" });
    let openai_exhausted = Run::start(vec![
        cut_off(&[reasoning()], &details),
        cut_off(&[reasoning()], &details),
        cut_off(&[reasoning()], &details),
    ]);
    openai_exhausted.config_set("retries", json!(2));
    let output = openai_exhausted.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(!openai_exhausted.session.join("result.md").exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 2 retries"), "{stderr}");
    assert!(stderr.contains("max_output_tokens"), "{stderr}");
    assert_eq!(openai_exhausted.fake.requests().len(), 3);

    let openrouter_empty_length = || {
        Answer::RawStream(openrouter_sse(
            &[
                json!({
                    "id": "gen-loop",
                    "choices": [{
                        "index": 0,
                        "delta": { "role": "assistant", "reasoning": "aaaaaa" },
                        "finish_reason": "length",
                    }],
                }),
                json!({
                    "id": "gen-loop",
                    "choices": [],
                    "usage": { "prompt_tokens": 100, "completion_tokens": 1000 },
                }),
            ],
            &[],
            true,
        ))
    };
    let openrouter_exhausted = start_openrouter(
        vec![
            openrouter_empty_length(),
            openrouter_empty_length(),
            openrouter_empty_length(),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    openrouter_exhausted.config_set("retries", json!(2));
    let output = openrouter_exhausted.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(!openrouter_exhausted.session.join("result.md").exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 2 retries"), "{stderr}");
    assert!(stderr.contains("length"), "{stderr}");
    assert_eq!(openrouter_exhausted.fake.requests().len(), 3);
    assert_eq!(openrouter_exhausted.journal()[0]["output_tokens"], 1000);

    let openrouter_empty_stop = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-empty-stop",
                "choices": [{
                    "index": 0,
                    "delta": { "role": "assistant", "reasoning": "hmm", "content": "" },
                    "finish_reason": "stop",
                }],
            }),
            json!({
                "id": "gen-empty-stop",
                "choices": [],
                "usage": { "prompt_tokens": 40, "completion_tokens": 15 },
            }),
        ],
        &[],
        true,
    ));
    let openrouter_recovered = start_openrouter(
        vec![
            openrouter_empty_stop,
            openrouter_text_reply("Recovered OpenRouter.", 50, Some(10), 8),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    openrouter_recovered.run_to_reply();
    assert_eq!(openrouter_recovered.result(), "Recovered OpenRouter.");
    let second_messages = openrouter_recovered.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert!(
        second_messages
            .iter()
            .all(|item| item["role"] != "assistant")
    );
}

#[test]
fn openrouter_ignores_bash_transcript_edits_and_resumes_interrupted_call() {
    let edit_turn = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-edit",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_edit",
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": "{\"command\":\"cp edited.json \\\"$SMENOS_SESSION/transcript.json\\\"\"}",
                            },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-edit",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let run = start_openrouter(
        vec![edit_turn, openrouter_text_reply("Done.", 20, Some(0), 5)],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let edited = json!({
        "items": [
            openrouter_user("Summary."),
        ]
    });
    std::fs::write(run.workdir.join("edited.json"), edited.to_string()).expect("write edited");
    run.run_to_reply();
    let transcript = run.transcript();
    assert_eq!(transcript.len(), 4);
    assert_eq!(transcript[0], openrouter_user(TASK));
    assert_eq!(transcript[1]["role"], "assistant");
    assert_eq!(transcript[1]["tool_calls"][0]["id"], "call_edit");
    assert_eq!(transcript[2]["role"], "tool");
    assert_eq!(transcript[2]["tool_call_id"], "call_edit");
    assert_eq!(
        transcript[3],
        json!({ "role": "assistant", "content": "Done." })
    );
    assert_eq!(run.events(), ["model", "tool", "model", "end"]);
    assert!(!run.session.join("state/accepted.json").exists());

    let wait_turn = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-wait",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_wait",
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": json!({ "command": WAITING_COMMAND }).to_string(),
                            },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-wait",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let interrupted = start_openrouter(
        vec![wait_turn, openrouter_text_reply("Resumed.", 30, Some(0), 5)],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let mut agent = interrupted.agent().spawn().expect("spawn");
    let pid = interrupted.wait_for_started();
    agent.kill().expect("kill");
    agent.wait().expect("wait");
    interrupted.release(&pid);
    interrupted.run_to_reply();
    assert_eq!(interrupted.result(), "Resumed.");
    let second = interrupted.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second[3]["role"], "tool");
    assert_eq!(second[3]["tool_call_id"], "call_wait");
    assert!(
        second[3]["content"]
            .as_str()
            .expect("lost note")
            .contains("the agent process stopped before this call finished")
    );
}

#[test]
fn openrouter_config_validation_and_provider_mismatch_are_rejected() {
    let with_auth_base = Run::start(vec![]);
    with_auth_base.config_set("provider", json!("openrouter"));
    let output = with_auth_base.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("auth_base is only used with provider \"openai-responses\"")
    );

    let zero_max = start_openrouter(vec![], json!({ "api_key": "sk-or-v1-fixture" }));
    zero_max.config_set("max_output_tokens", json!(0));
    let output = zero_max.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("max_output_tokens is 0"));

    let switched = Run::start(vec![stream(&[message("First.")])]);
    switched.run_to_reply();
    let path = switched.session.join("config.json");
    let mut cfg: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
    cfg.as_object_mut().expect("object").remove("auth_base");
    cfg["provider"] = json!("openrouter");
    std::fs::write(&path, cfg.to_string()).expect("write");
    let output = switched.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("this session ran with provider"));
}

#[test]
fn openrouter_adversarial_stream_tool_calls_reasoning_and_auth_regressions() {
    let missing_index_tool_call = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-noidx",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_noidx",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "{\"command\":\"touch should_not_run\"}" },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-noidx",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let empty_tool_calls_finish = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-empty-tc",
                "choices": [{ "index": 0, "delta": { "role": "assistant" }, "finish_reason": "tool_calls" }],
            }),
            json!({
                "id": "gen-empty-tc",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let missing_id_tool_call = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-noid",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "{\"command\":\"touch should_not_run\"}" },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-noid",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let missing_name_tool_call = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-noname",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_noname",
                            "type": "function",
                            "function": { "name": "", "arguments": "{\"command\":\"touch should_not_run\"}" },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-noname",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let run = start_openrouter(
        vec![
            missing_index_tool_call,
            empty_tool_calls_finish,
            missing_id_tool_call,
            missing_name_tool_call,
            openrouter_text_reply("Recovered after malformed calls.", 20, Some(0), 5),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Recovered after malformed calls.");
    assert!(!run.workdir.join("should_not_run").exists());
    assert_eq!(
        run.events(),
        ["retry", "retry", "retry", "retry", "model", "end"]
    );

    let trailing_empty_finish_reason = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-len",
                "choices": [{
                    "index": 0,
                    "delta": { "role": "assistant", "content": "Cut off." },
                    "finish_reason": "length",
                }],
            }),
            json!({
                "id": "gen-len",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "" }],
                "usage": { "prompt_tokens": 20, "completion_tokens": 30 },
            }),
        ],
        &[],
        true,
    ));
    let run_len = start_openrouter(
        vec![
            trailing_empty_finish_reason,
            openrouter_text_reply("Continued.", 30, Some(0), 5),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    run_len.run_to_reply();
    assert_eq!(run_len.result(), "Continued.");
    assert_eq!(run_len.fake.requests().len(), 2);
    assert_eq!(
        run_len.journal()[0]["incomplete"],
        json!({ "reason": "length" })
    );

    let unflushed_eof_402 = Answer::RawStream(
        "data: {\"error\":{\"code\":402,\"message\":\"Out of credits at EOF\"}}\n".to_owned(),
    );
    let run_eof_402 = start_openrouter(
        vec![unflushed_eof_402],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = run_eof_402.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert_eq!(run_eof_402.fake.requests().len(), 1);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Out of credits at EOF"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let reasoning_edge = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-r",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "reasoning_details": [
                            {
                                "type": "reasoning.text",
                                "text": "Part A. ",
                                "format": "anthropic-claude-v1",
                                "index": 0,
                            },
                        ],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-r",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "reasoning_details": [
                            {
                                "type": "reasoning.text",
                                "text": "Part B.",
                                "signature": "sig-merged",
                            },
                            {
                                "type": "reasoning.summary",
                                "summary": "Sum 1. ",
                                "index": 1,
                            },
                        ],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-r",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "reasoning_details": [
                            {
                                "type": "reasoning.summary",
                                "summary": "Sum 2.",
                            },
                            {
                                "type": "reasoning.encrypted",
                                "data": "blob-one",
                                "id": null,
                                "index": 0,
                            },
                            {
                                "type": "reasoning.encrypted",
                                "data": "blob-two",
                                "id": null,
                                "index": 0,
                            },
                        ],
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_r",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "{\"command\":\"echo ok\"}" },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-r",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let run_reasoning = start_openrouter(
        vec![
            reasoning_edge,
            openrouter_text_reply("Done.", 30, Some(0), 5),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    run_reasoning.run_to_reply();
    let second_messages = run_reasoning.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(
        second_messages[2]["reasoning_details"],
        json!([
            {
                "type": "reasoning.text",
                "text": "Part A. Part B.",
                "signature": "sig-merged",
                "format": "anthropic-claude-v1",
                "index": 0,
            },
            {
                "type": "reasoning.summary",
                "summary": "Sum 1. Sum 2.",
                "index": 1,
            },
            {
                "type": "reasoning.encrypted",
                "data": "blob-one",
                "id": null,
                "index": 0,
            },
            {
                "type": "reasoning.encrypted",
                "data": "blob-two",
                "id": null,
                "index": 0,
            },
        ])
    );

    for bad_token in ["   ", "sk-or-v1 with space", "sk-or-v1-nonascii-\u{00e9}"] {
        let bad_run = start_openrouter(vec![], json!({ "api_key": bad_token }));
        let output = bad_run.run();
        assert_eq!(output.status.code(), Some(1));
        assert!(bad_run.fake.requests().is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("has no valid non-empty string api_key"),
            "{stderr}"
        );
        assert!(!stderr.contains(bad_token), "{stderr}");
    }
}

type ProxyRequests = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

struct TestUnixProxy {
    dir: PathBuf,
    socket: PathBuf,
    requests: ProxyRequests,
    active_tunnels: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

enum ProxyMode {
    Forward {
        upstream: String,
        inject_token: String,
    },
    StaticResponse {
        status: String,
        proxy_error: Option<String>,
        body: String,
    },
}

impl TestUnixProxy {
    fn start(upstream: String, inject_token: &str) -> Self {
        Self::start_mode(ProxyMode::Forward {
            upstream,
            inject_token: inject_token.to_owned(),
        })
    }

    fn start_error(status: &str, proxy_error: Option<&str>, body: &str) -> Self {
        Self::start_mode(ProxyMode::StaticResponse {
            status: status.to_owned(),
            proxy_error: proxy_error.map(str::to_owned),
            body: body.to_owned(),
        })
    }

    fn start_mode(mode: ProxyMode) -> Self {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::{Shutdown, TcpStream};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex, atomic::AtomicUsize};

        let dir = std::env::temp_dir().join(format!(
            "smenos-agent-proxy-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create proxy dir");
        let socket = dir.join("p.sock");
        let listener = UnixListener::bind(&socket).expect("bind test proxy unix socket");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let active_tunnels = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&requests);
        let active = Arc::clone(&active_tunnels);
        let mode = Arc::new(mode);
        std::thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut client) = incoming else {
                    break;
                };
                let mode = Arc::clone(&mode);
                let seen = Arc::clone(&seen);
                let active = Arc::clone(&active);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(client.try_clone().expect("clone unix"));
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    let mut headers = Vec::new();
                    let mut content_length: usize = 0;
                    let mut incoming_auth: Option<String> = None;
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = header.trim_end_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = trimmed.split_once(':') {
                            let val = value.trim().to_owned();
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = val.parse().unwrap_or(0);
                            } else if name.eq_ignore_ascii_case("authorization") {
                                incoming_auth = Some(val);
                            } else if !name.eq_ignore_ascii_case("host")
                                && !name.eq_ignore_ascii_case("connection")
                            {
                                headers.push((name.to_owned(), val));
                            }
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    if content_length > 0 && reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    seen.lock()
                        .expect("lock requests")
                        .push((format!("{method} {path}"), incoming_auth));
                    match mode.as_ref() {
                        ProxyMode::StaticResponse {
                            status,
                            proxy_error,
                            body,
                        } => {
                            let mut resp = format!("HTTP/1.1 {status}\r\n");
                            if let Some(kind) = proxy_error {
                                resp.push_str(&format!("X-Smenos-Proxy-Error: {kind}\r\n"));
                            }
                            resp.push_str(&format!(
                                "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            ));
                            let _ = client.write_all(resp.as_bytes());
                            let _ = client.flush();
                            let _ = client.shutdown(Shutdown::Both);
                        }
                        ProxyMode::Forward {
                            upstream,
                            inject_token,
                        } => {
                            if method != "POST" || path != "/responses" {
                                let _ = client.write_all(
                                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                return;
                            }
                            let Ok(mut upstream_stream) = TcpStream::connect(upstream) else {
                                let _ = client.write_all(
                                    b"HTTP/1.1 502 Bad Gateway\r\nX-Smenos-Proxy-Error: connection\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                return;
                            };
                            active.fetch_add(1, Ordering::SeqCst);
                            let mut req = format!(
                                "POST {path} HTTP/1.1\r\nHost: {upstream}\r\nAuthorization: Bearer {inject_token}\r\nContent-Length: {}\r\nConnection: close\r\n",
                                body.len()
                            );
                            for (name, value) in &headers {
                                req.push_str(&format!("{name}: {value}\r\n"));
                            }
                            req.push_str("\r\n");
                            if upstream_stream.write_all(req.as_bytes()).is_ok()
                                && upstream_stream.write_all(&body).is_ok()
                                && upstream_stream.flush().is_ok()
                            {
                                let mut c_read = client.try_clone().expect("clone client");
                                let mut u_write =
                                    upstream_stream.try_clone().expect("clone upstream");
                                let t = std::thread::spawn(move || {
                                    let _ = std::io::copy(&mut c_read, &mut u_write);
                                    let _ = u_write.shutdown(Shutdown::Both);
                                    let _ = c_read.shutdown(Shutdown::Both);
                                });
                                let _ = std::io::copy(&mut upstream_stream, &mut client);
                                let _ = client.shutdown(Shutdown::Both);
                                let _ = upstream_stream.shutdown(Shutdown::Both);
                                let _ = t.join();
                            } else {
                                let _ = client.shutdown(Shutdown::Both);
                                let _ = upstream_stream.shutdown(Shutdown::Both);
                            }
                            active.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                });
            }
        });
        Self {
            dir,
            socket,
            requests,
            active_tunnels,
        }
    }

    fn requests(&self) -> Vec<(String, Option<String>)> {
        self.requests.lock().expect("lock requests").clone()
    }

    fn active_tunnels(&self) -> usize {
        self.active_tunnels.load(Ordering::SeqCst)
    }
}

impl Drop for TestUnixProxy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn agent_works_through_proxy_socket_without_auth_file_for_streaming_and_bash() {
    let run = Run::start(vec![
        stream(&[call(
            "c1",
            "env | grep -i proxy || echo no-proxy-env; echo via-proxy > out.txt",
        )]),
        stream(&[message("Done via proxy.")]),
    ]);
    std::fs::remove_file(run.root.join("auth.json")).expect("remove local auth file");
    let target = run
        .fake
        .base
        .strip_prefix("http://")
        .expect("http fake base")
        .to_owned();
    let proxy = TestUnixProxy::start(target, "host-injected-token");
    run.use_proxy_socket(json!(proxy.socket));

    run.run_to_reply();
    assert_eq!(run.result(), "Done via proxy.");
    assert_eq!(
        std::fs::read_to_string(run.workdir.join("out.txt")).expect("read out.txt"),
        "via-proxy\n"
    );

    let seen = proxy.requests();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter()
            .all(|(line, auth)| line == "POST /responses" && auth.is_none()),
        "agent must send POST /responses with no Authorization header, got {seen:?}"
    );
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].header("authorization"),
        "Bearer host-injected-token"
    );
    assert_eq!(
        requests[1].header("authorization"),
        "Bearer host-injected-token"
    );

    let transcript = run.transcript();
    let tool_out = transcript
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .map(output)
        .expect("tool output");
    assert!(tool_out.contains("no-proxy-env"), "{tool_out}");
    assert!(!tool_out.contains("HTTP_PROXY"), "{tool_out}");
    assert!(!tool_out.contains("HTTPS_PROXY"), "{tool_out}");
}

#[test]
fn agent_inside_bwrap_unshare_net_reaches_host_fake_only_via_proxy_socket() {
    use std::net::TcpListener;
    use std::sync::{Arc, atomic::AtomicUsize};

    let forbidden_listener = TcpListener::bind("127.0.0.1:0").expect("bind forbidden");
    let forbidden_port = forbidden_listener
        .local_addr()
        .expect("forbidden addr")
        .port();
    let forbidden_hits = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&forbidden_hits);
    std::thread::spawn(move || {
        for incoming in forbidden_listener.incoming() {
            if incoming.is_err() {
                break;
            }
            hits.fetch_add(1, Ordering::SeqCst);
        }
    });

    let probe_cmd = format!(
        "python3 -c 'import socket; \
         r = []; \
         [r.append((h, p, (lambda s: (s.settimeout(1.0), s.connect((h, p))) )(socket.socket()))) for h, p in [(\"127.0.0.1\", {forbidden_port}), (\"1.1.1.1\", 443)]]' \
         2>&1 || echo direct-blocked"
    );
    let run = Run::start(vec![
        stream(&[call("c1", &probe_cmd)]),
        stream(&[message("Isolated success.")]),
    ]);
    std::fs::remove_file(run.root.join("auth.json")).expect("remove local auth file");
    let target = run
        .fake
        .base
        .strip_prefix("http://")
        .expect("http fake base")
        .to_owned();
    let proxy = TestUnixProxy::start(target, "bwrap-host-token");
    run.use_proxy_socket(json!("/run/smenos-proxy.sock"));

    let agent_bin = smenos_binary()
        .canonicalize()
        .expect("canonical smenos bin");
    let root_canon = run.root.canonicalize().expect("canonical root");
    let session_canon = run.session.canonicalize().expect("canonical session");
    let workdir_canon = run.workdir.canonicalize().expect("canonical workdir");
    run.config_set("workdir", json!(workdir_canon));
    let mut cmd = Command::new("bwrap");
    cmd.args(["--unshare-pid", "--unshare-net", "--die-with-parent"]);
    for dir in ["/usr", "/etc", "/nix/store"] {
        if Path::new(dir).is_dir() {
            cmd.arg("--ro-bind").arg(dir).arg(dir);
        }
    }
    for link in ["/bin", "/sbin", "/lib", "/lib64", "/lib32"] {
        let path = Path::new(link);
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(path).expect("read link");
                cmd.arg("--symlink").arg(target).arg(path);
            } else if meta.is_dir() {
                cmd.arg("--ro-bind").arg(path).arg(path);
            }
        }
    }
    cmd.args(["--proc", "/proc", "--dev", "/dev"])
        .arg("--ro-bind")
        .arg(&agent_bin)
        .arg(&agent_bin)
        .arg("--bind")
        .arg(&root_canon)
        .arg(&root_canon)
        .arg("--bind")
        .arg(&proxy.socket)
        .arg("/run/smenos-proxy.sock")
        .arg("--clearenv")
        .arg("--setenv")
        .arg("PATH")
        .arg("/usr/bin:/bin")
        .arg("--setenv")
        .arg("HOME")
        .arg(root_canon.join("home"))
        .arg("--")
        .arg(&agent_bin)
        .arg("agent")
        .arg("run")
        .arg(&session_canon);
    let output = cmd.output().expect("run bwrap agent");
    assert!(
        output.status.success(),
        "bwrap agent failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(run.result(), "Isolated success.");
    assert_eq!(forbidden_hits.load(Ordering::SeqCst), 0);
    assert_eq!(proxy.requests().len(), 2);
    assert_eq!(
        run.fake.requests()[0].header("authorization"),
        "Bearer bwrap-host-token"
    );
    let tool_out = run
        .transcript()
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .map(self::output)
        .expect("tool output")
        .to_owned();
    assert!(tool_out.contains("direct-blocked"), "{tool_out}");
}

#[test]
fn agent_refuses_blank_missing_non_socket_or_conflicting_proxy_socket_and_auth_file() {
    let both = Run::start(vec![]);
    both.config_set("proxy_socket", json!(both.root.join("p.sock")));
    let out = both.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("auth_file and proxy_socket cannot both be set"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let with_auth_base = Run::start(vec![]);
    with_auth_base.config_remove("auth_file");
    with_auth_base.config_set("proxy_socket", json!(with_auth_base.root.join("p.sock")));
    let out = with_auth_base.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("auth_base is not used with proxy_socket"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let neither = Run::start(vec![]);
    neither.config_remove("auth_file");
    let out = neither.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("auth_file is missing"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let blank = Run::start(vec![]);
    blank.use_proxy_socket(json!("   "));
    let out = blank.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("proxy_socket is blank"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let missing = Run::start(vec![]);
    missing.use_proxy_socket(json!(missing.root.join("missing.sock")));
    let out = missing.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("proxy_socket"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let regular = Run::start(vec![]);
    let regular_file = regular.root.join("not-a-socket");
    std::fs::write(&regular_file, "hello").expect("write regular file");
    regular.use_proxy_socket(json!(regular_file));
    let out = regular.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not a Unix socket"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn agent_fails_fast_on_proxy_403_and_respects_proxy_error_headers() {
    let run = Run::start(vec![]);
    let proxy = TestUnixProxy::start_error("403 Forbidden", None, "");
    run.use_proxy_socket(json!(proxy.socket));
    run.config_set("retries", json!(4));

    let out = run.run();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("403"), "{stderr}");
    assert!(
        !run.events().contains(&"retry".to_owned()),
        "expected fail-fast with zero retries, got {:?}",
        run.events()
    );
    assert!(run.fake.requests().is_empty());

    let fatal_run = Run::start(vec![]);
    let fatal_proxy =
        TestUnixProxy::start_error("401 Unauthorized", Some("fatal"), "login expired on host");
    fatal_run.use_proxy_socket(json!(fatal_proxy.socket));
    fatal_run.config_set("retries", json!(4));

    let out = fatal_run.run();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("login expired on host"), "{stderr}");
    assert!(!fatal_run.events().contains(&"retry".to_owned()));

    let retry_run = Run::start(vec![]);
    let retry_proxy = TestUnixProxy::start_error(
        "503 Service Unavailable",
        Some("retry"),
        "refresh answered 503",
    );
    retry_run.use_proxy_socket(json!(retry_proxy.socket));
    retry_run.config_set("retries", json!(2));
    retry_run.config_set("retry_wait_seconds", json!(0));

    let out = retry_run.run();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("gave up after 2 retries"), "{stderr}");
    assert_eq!(
        retry_run
            .events()
            .iter()
            .filter(|e| e.as_str() == "retry")
            .count(),
        2
    );

    let redir_run = Run::start(vec![]);
    let redir_proxy =
        TestUnixProxy::start_error("302 Found\r\nLocation: http://127.0.0.1:9/steal", None, "");
    redir_run.use_proxy_socket(json!(redir_proxy.socket));
    redir_run.config_set("retries", json!(3));

    let out = redir_run.run();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("the model API answered 302"), "{stderr}");
    assert!(!redir_run.events().contains(&"retry".to_owned()));
    assert_eq!(redir_proxy.requests().len(), 1);
}

#[test]
fn agent_proxy_bridge_tears_down_stalled_tunnel_on_timeout() {
    let run = Run::start_with(
        vec![Answer::Stall(vec![]), stream(&[message("Recovered.")])],
        LOGIN_LIFETIME_SECONDS,
        1,
    );
    let target = run
        .fake
        .base
        .strip_prefix("http://")
        .expect("http fake base")
        .to_owned();
    let proxy = TestUnixProxy::start(target, "host-token");
    run.use_proxy_socket(json!(proxy.socket));

    run.run_to_reply();
    assert_eq!(run.result(), "Recovered.");
    assert!(run.events().contains(&"retry".to_owned()));
    wait_for("stalled proxy tunnel to tear down", || {
        proxy.active_tunnels() == 0
    });
}

#[test]
fn fresh_transcript_rejections_record_end_reason_rejected_across_providers() {
    for status in [400, 413, 422] {
        let run = Run::start(vec![Answer::Status(
            status,
            json!({ "error": { "message": format!("bad {status}") } }),
        )]);
        let output = run.run();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(run.fake.requests().len(), 1);
        let journal = run.journal();
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0]["event"], "end");
        assert_eq!(journal[0]["reason"], "rejected");
        assert!(
            journal[0]["error"]
                .as_str()
                .expect("error string")
                .contains(&format!("status {status}")),
            "{}",
            journal[0]
        );
    }

    let openai_stream = Run::start(vec![Answer::Stream(vec![refused_in_stream()])]);
    let output = openai_stream.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(openai_stream.fake.requests().len(), 1);
    let journal = openai_stream.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "rejected");

    let mid_run_then_fresh = Run::start(vec![
        stream(&[call("c1", "echo one")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    let output = mid_run_then_fresh.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(mid_run_then_fresh.fake.requests().len(), 4);
    assert_eq!(
        mid_run_then_fresh.events(),
        ["model", "tool", "rejected", "rejected", "end"]
    );
    let end = mid_run_then_fresh.journal().pop().expect("end event");
    assert_eq!(end["reason"], "rejected");

    let anthropic_http = start_anthropic(
        vec![Answer::Status(
            400,
            json!({ "type": "error", "error": { "type": "invalid_request_error", "message": "bad model" } }),
        )],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = anthropic_http.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(anthropic_http.fake.requests().len(), 1);
    let journal = anthropic_http.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "rejected");

    let anthropic_sse = start_anthropic(
        vec![anthropic_stream(vec![json!({
            "type": "error",
            "error": { "type": "invalid_request_error", "message": "bad prompt" },
        })])],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = anthropic_sse.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(anthropic_sse.fake.requests().len(), 1);
    let journal = anthropic_sse.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "rejected");

    let openrouter_http = start_openrouter(
        vec![Answer::Status(
            422,
            json!({ "error": { "message": "invalid openrouter model" } }),
        )],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = openrouter_http.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(openrouter_http.fake.requests().len(), 1);
    let journal = openrouter_http.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "rejected");

    let transient = Run::start(vec![
        Answer::Status(500, json!({ "error": { "message": "server error" } })),
        Answer::Status(500, json!({ "error": { "message": "server error" } })),
    ]);
    transient.config_set("retries", json!(1));
    transient.config_set("retry_wait_seconds", json!(0));
    let output = transient.run();
    assert_eq!(output.status.code(), Some(1));
    let end = transient.journal().pop().expect("end event");
    assert_eq!(end["reason"], "failed");

    let unauthorized = Run::start(vec![Answer::Status(
        401,
        json!({ "error": { "message": "bad token" } }),
    )]);
    let output = unauthorized.run();
    assert_eq!(output.status.code(), Some(1));
    let end = unauthorized.journal().pop().expect("end event");
    assert_eq!(end["reason"], "failed");
}

const ROLLBACK_OUTPUT_STUB: &str = "[agent] the model API rejected the request after this command; its output was omitted from the transcript. Files are untouched; inspect selectively or take a different step.";
const NEUTRAL_RESET_NOTE: &str =
    "[agent] The transcript was started again from the task. Files are untouched.";

fn kept_transcript_named(run: &Run, name: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(run.session.join("transcripts").join(name))
        .expect("read named kept transcript");
    serde_json::from_str::<Value>(&text).expect("a JSON transcript")["items"]
        .as_array()
        .expect("the items")
        .clone()
}

fn openrouter_tool_call_reply(call_id: &str, command: &str) -> Answer {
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

#[test]
fn refusal_rollback_stubs_only_last_turn_outputs_and_preserves_prefix_inbox_and_session_id_across_providers()
 {
    let flagged_cmd =
        "cat flagged.txt; printf 'inbox notice' > \"$SMENOS_SESSION/inbox/01-note.md\"";

    let openai = Run::start(vec![
        stream(&[call("c1", "printf 'turn-one-ok\\n'")]),
        stream(&[call("c2", flagged_cmd)]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Recovered via rollback.")]),
    ]);
    std::fs::write(
        openai.workdir.join("flagged.txt"),
        "flagged-secret-payload\n",
    )
    .expect("write flagged fixture");
    openai.run_to_reply();
    assert_eq!(openai.result(), "Recovered via rollback.");
    let requests = openai.fake.requests();
    assert_eq!(requests.len(), 4);
    let session_id = requests[0].header("session_id").to_owned();
    let cache_key = requests[0].json()["prompt_cache_key"]
        .as_str()
        .expect("prompt_cache_key")
        .to_owned();
    for request in &requests {
        assert_eq!(request.header("session_id"), session_id);
        assert_eq!(request.json()["prompt_cache_key"], cache_key);
    }
    let inputs = openai.inputs();
    assert_eq!(inputs[3].len(), inputs[2].len());
    assert_eq!(inputs[3].len(), 6);
    assert_eq!(inputs[3][0], user(TASK));
    assert_eq!(inputs[3][1]["call_id"], "c1");
    assert!(output(&inputs[3][2]).starts_with("turn-one-ok\n[exit 0, "));
    assert_eq!(inputs[3][3]["call_id"], "c2");
    assert_eq!(output(&inputs[3][4]), ROLLBACK_OUTPUT_STUB);
    assert_eq!(inputs[3][5], user("inbox notice"));
    assert!(!requests[3].body.contains("flagged-secret-payload"));
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert!(!requests[3].body.contains("cyber_policy"));
    assert_eq!(kept_transcripts(&openai), ["2.json"]);
    assert_eq!(kept_transcript(&openai, 2), inputs[2]);
    assert!(output(&kept_transcript(&openai, 2)[4]).contains("flagged-secret-payload"));
    let rejected_event = openai
        .journal()
        .into_iter()
        .find(|event| event["event"] == "rejected")
        .expect("rejected event");
    assert_eq!(rejected_event["action"], "rollback");
    assert_eq!(rejected_event["turn"], 2);
    assert_eq!(rejected_event["kept"], "transcripts/2.json");
    assert_eq!(rejected_event["error"], refused_in_stream().to_string());

    let anthropic_err = json!({
        "type": "error",
        "error": { "type": "invalid_request_error", "message": REFUSED_MESSAGE },
    });
    let anthropic = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "bash",
                    "input": { "command": "printf 'turn-one-ok\\n'" },
                })],
                "tool_use",
                30,
                0,
                0,
                10,
            )),
            anthropic_stream(anthropic_reply_events(
                &[
                    json!({ "type": "thinking", "thinking": "Inspecting.", "signature": "sig-2" }),
                    json!({
                        "type": "tool_use",
                        "id": "toolu_2",
                        "name": "bash",
                        "input": { "command": flagged_cmd },
                    }),
                ],
                "tool_use",
                50,
                0,
                20,
                15,
            )),
            Answer::Status(400, anthropic_err.clone()),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Recovered via rollback." })],
                "end_turn",
                40,
                0,
                30,
                10,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    std::fs::write(
        anthropic.workdir.join("flagged.txt"),
        "flagged-secret-payload\n",
    )
    .expect("write flagged fixture");
    anthropic.run_to_reply();
    assert_eq!(anthropic.result(), "Recovered via rollback.");
    let requests = anthropic.fake.requests();
    assert_eq!(requests.len(), 4);
    let post_rollback_messages = requests[3].json()["messages"]
        .as_array()
        .expect("anthropic messages")
        .clone();
    assert_eq!(post_rollback_messages.len(), 5);
    assert_eq!(post_rollback_messages[0], anthropic_user(TASK));
    assert_eq!(post_rollback_messages[1]["content"][0]["id"], "toolu_1");
    assert!(
        post_rollback_messages[2]["content"][0]["content"]
            .as_str()
            .expect("turn 1 tool_result")
            .starts_with("turn-one-ok\n[exit 0, ")
    );
    assert_eq!(post_rollback_messages[3]["content"][0]["type"], "thinking");
    assert_eq!(post_rollback_messages[3]["content"][1]["id"], "toolu_2");
    let merged_turn2_user = post_rollback_messages[4]["content"]
        .as_array()
        .expect("merged turn 2 user content");
    assert_eq!(merged_turn2_user.len(), 2);
    assert_eq!(merged_turn2_user[0]["type"], "tool_result");
    assert_eq!(merged_turn2_user[0]["tool_use_id"], "toolu_2");
    assert_eq!(merged_turn2_user[0]["content"], ROLLBACK_OUTPUT_STUB);
    assert_eq!(merged_turn2_user[1]["text"], "inbox notice");
    assert!(!requests[3].body.contains("flagged-secret-payload"));
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert_eq!(kept_transcripts(&anthropic), ["2.json"]);
    let kept_anthropic = kept_transcript(&anthropic, 2);
    assert!(
        kept_anthropic[4]["content"][0]["content"]
            .as_str()
            .expect("kept anthropic tool_result")
            .contains("flagged-secret-payload")
    );
    let rejected_event = anthropic
        .journal()
        .into_iter()
        .find(|event| event["event"] == "rejected")
        .expect("rejected event");
    assert_eq!(rejected_event["action"], "rollback");
    assert_eq!(rejected_event["turn"], 2);
    assert_eq!(rejected_event["kept"], "transcripts/2.json");
    assert_eq!(
        rejected_event["error"],
        format!("status 400: {anthropic_err}")
    );

    let openrouter_err = json!({ "error": { "message": REFUSED_MESSAGE } });
    let openrouter = start_openrouter(
        vec![
            openrouter_tool_call_reply("call_1", "printf 'turn-one-ok\\n'"),
            openrouter_tool_call_reply("call_2", flagged_cmd),
            Answer::Status(400, openrouter_err.clone()),
            openrouter_text_reply("Recovered via rollback.", 30, Some(15), 10),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    std::fs::write(
        openrouter.workdir.join("flagged.txt"),
        "flagged-secret-payload\n",
    )
    .expect("write flagged fixture");
    openrouter.run_to_reply();
    assert_eq!(openrouter.result(), "Recovered via rollback.");
    let requests = openrouter.fake.requests();
    assert_eq!(requests.len(), 4);
    let post_rollback_messages = requests[3].json()["messages"]
        .as_array()
        .expect("openrouter messages")
        .clone();
    assert_eq!(post_rollback_messages.len(), 7);
    assert_eq!(post_rollback_messages[0]["role"], "system");
    assert_eq!(post_rollback_messages[1], openrouter_user(TASK));
    assert_eq!(post_rollback_messages[2]["tool_calls"][0]["id"], "call_1");
    assert!(
        post_rollback_messages[3]["content"]
            .as_str()
            .expect("turn 1 tool content")
            .starts_with("turn-one-ok\n[exit 0, ")
    );
    assert_eq!(post_rollback_messages[4]["tool_calls"][0]["id"], "call_2");
    assert_eq!(post_rollback_messages[5]["role"], "tool");
    assert_eq!(post_rollback_messages[5]["tool_call_id"], "call_2");
    assert_eq!(post_rollback_messages[5]["content"], ROLLBACK_OUTPUT_STUB);
    assert_eq!(post_rollback_messages[6], openrouter_user("inbox notice"));
    assert!(!requests[3].body.contains("flagged-secret-payload"));
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert_eq!(kept_transcripts(&openrouter), ["2.json"]);
    assert!(
        kept_transcript(&openrouter, 2)[4]["content"]
            .as_str()
            .expect("kept openrouter tool content")
            .contains("flagged-secret-payload")
    );
    let rejected_event = openrouter
        .journal()
        .into_iter()
        .find(|event| event["event"] == "rejected")
        .expect("rejected event");
    assert_eq!(rejected_event["action"], "rollback");
    assert_eq!(rejected_event["turn"], 2);
    assert_eq!(rejected_event["kept"], "transcripts/2.json");
    assert_eq!(
        rejected_event["error"],
        format!("status 400: {openrouter_err}")
    );
}

#[test]
fn refusal_escalates_from_rollback_to_neutral_reset_to_fresh_rejected_across_providers() {
    let openai = Run::start(vec![
        stream(&[call("c1", "printf 'sensitive-output\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    let result = openai.run();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains(REFUSED_MESSAGE));
    let requests = openai.fake.requests();
    assert_eq!(requests.len(), 4);
    let session_id = requests[0].header("session_id").to_owned();
    let cache_key = requests[0].json()["prompt_cache_key"]
        .as_str()
        .expect("prompt_cache_key")
        .to_owned();
    for request in &requests {
        assert_eq!(request.header("session_id"), session_id);
        assert_eq!(request.json()["prompt_cache_key"], cache_key);
    }
    let inputs = openai.inputs();
    assert_eq!(output(&inputs[2][2]), ROLLBACK_OUTPUT_STUB);
    assert_eq!(inputs[3], vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert!(!requests[3].body.contains("transcripts/"));
    assert_eq!(kept_transcripts(&openai), ["1-2.json", "1.json"]);
    assert_eq!(kept_transcript_named(&openai, "1.json"), inputs[1]);
    assert_eq!(kept_transcript_named(&openai, "1-2.json"), inputs[2]);
    assert_eq!(
        openai.events(),
        ["model", "tool", "rejected", "rejected", "end"]
    );
    let journal = openai.journal();
    assert_eq!(journal[2]["action"], "rollback");
    assert_eq!(journal[2]["turn"], 1);
    assert_eq!(journal[2]["kept"], "transcripts/1.json");
    assert_eq!(journal[3]["action"], "reset");
    assert_eq!(journal[3]["turn"], 1);
    assert_eq!(journal[3]["kept"], "transcripts/1-2.json");
    assert_eq!(journal[4]["event"], "end");
    assert_eq!(journal[4]["reason"], "rejected");
    assert_eq!(
        openai.transcript(),
        vec![user(TASK), user(NEUTRAL_RESET_NOTE)]
    );

    let openai_recover = Run::start(vec![
        stream(&[call("c1", "printf 'sensitive-output\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Recovered after neutral reset.")]),
    ]);
    openai_recover.run_to_reply();
    assert_eq!(openai_recover.result(), "Recovered after neutral reset.");
    assert_eq!(kept_transcripts(&openai_recover), ["1-2.json", "1.json"]);
    assert_eq!(
        openai_recover.events(),
        ["model", "tool", "rejected", "rejected", "model", "end"]
    );

    let anthropic_err = json!({
        "type": "error",
        "error": { "type": "invalid_request_error", "message": REFUSED_MESSAGE },
    });
    let anthropic = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "bash",
                    "input": { "command": "printf 'sensitive-output\\n'" },
                })],
                "tool_use",
                30,
                0,
                0,
                10,
            )),
            Answer::Status(400, anthropic_err.clone()),
            Answer::Status(400, anthropic_err.clone()),
            Answer::Status(400, anthropic_err),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = anthropic.run();
    assert_eq!(output.status.code(), Some(1));
    let requests = anthropic.fake.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[3].json()["messages"],
        json!([{
            "role": "user",
            "content": [
                { "type": "text", "text": TASK },
                { "type": "text", "text": NEUTRAL_RESET_NOTE },
            ],
        }])
    );
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert_eq!(kept_transcripts(&anthropic), ["1-2.json", "1.json"]);
    let journal = anthropic.journal();
    assert_eq!(journal[2]["action"], "rollback");
    assert_eq!(journal[2]["kept"], "transcripts/1.json");
    assert_eq!(journal[3]["action"], "reset");
    assert_eq!(journal[3]["kept"], "transcripts/1-2.json");
    assert_eq!(journal[4]["reason"], "rejected");

    let openrouter_err = json!({ "error": { "message": REFUSED_MESSAGE } });
    let openrouter = start_openrouter(
        vec![
            openrouter_tool_call_reply("call_1", "printf 'sensitive-output\\n'"),
            Answer::Status(422, openrouter_err.clone()),
            Answer::Status(422, openrouter_err.clone()),
            Answer::Status(422, openrouter_err),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = openrouter.run();
    assert_eq!(output.status.code(), Some(1));
    let requests = openrouter.fake.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[3].json()["messages"],
        json!([
            { "role": "system", "content": PROMPT },
            openrouter_user(TASK),
            openrouter_user(NEUTRAL_RESET_NOTE),
        ])
    );
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert_eq!(kept_transcripts(&openrouter), ["1-2.json", "1.json"]);
    let journal = openrouter.journal();
    assert_eq!(journal[2]["action"], "rollback");
    assert_eq!(journal[2]["kept"], "transcripts/1.json");
    assert_eq!(journal[3]["action"], "reset");
    assert_eq!(journal[3]["kept"], "transcripts/1-2.json");
    assert_eq!(journal[4]["reason"], "rejected");
}

#[test]
fn non_tool_output_turn_refusal_skips_rollback_directly_to_neutral_reset() {
    let openai = Run::start(vec![
        stream(&[message("Step 1 done.")]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Done after direct reset.")]),
    ]);
    openai.run_to_reply();
    std::fs::write(openai.session.join("inbox/01-continue.md"), "Continue.").expect("write inbox");
    openai.run_to_reply();
    assert_eq!(openai.result(), "Done after direct reset.");
    let inputs = openai.inputs();
    assert_eq!(inputs.len(), 3);
    assert_eq!(inputs[2], vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
    assert_eq!(kept_transcripts(&openai), ["1.json"]);
    let rejected: Vec<Value> = openai
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "rejected")
        .collect();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["action"], "reset");
    assert_eq!(rejected[0]["kept"], "transcripts/1.json");

    let anthropic = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Step 1 done." })],
                "end_turn",
                20,
                0,
                0,
                5,
            )),
            Answer::Status(
                400,
                json!({ "type": "error", "error": { "type": "invalid_request_error", "message": "refused" } }),
            ),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Done after direct reset." })],
                "end_turn",
                20,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    anthropic.run_to_reply();
    std::fs::write(anthropic.session.join("inbox/01-continue.md"), "Continue.")
        .expect("write inbox");
    anthropic.run_to_reply();
    assert_eq!(anthropic.result(), "Done after direct reset.");
    let rejected: Vec<Value> = anthropic
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "rejected")
        .collect();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["action"], "reset");
    assert_eq!(kept_transcripts(&anthropic), ["1.json"]);

    let openrouter = start_openrouter(
        vec![
            openrouter_text_reply("Step 1 done.", 20, Some(0), 5),
            Answer::Status(400, json!({ "error": { "message": "refused" } })),
            openrouter_text_reply("Done after direct reset.", 20, Some(0), 5),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    openrouter.run_to_reply();
    std::fs::write(openrouter.session.join("inbox/01-continue.md"), "Continue.")
        .expect("write inbox");
    openrouter.run_to_reply();
    assert_eq!(openrouter.result(), "Done after direct reset.");
    let rejected: Vec<Value> = openrouter
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "rejected")
        .collect();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["action"], "reset");
    assert_eq!(kept_transcripts(&openrouter), ["1.json"]);
}

#[test]
fn refusals_max_exhaustion_resets_transcript_before_exiting_so_restart_never_resends_refused_transcript()
 {
    let run = Run::start(vec![
        stream(&[call("c1", "printf 'bad-turn-1\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Recovered on restart.")]),
    ]);
    run.config_set("refusals_max", json!(1));
    let first = run.run();
    assert_eq!(first.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(stderr.contains("gave up after 1 refused transcripts: "));
    assert_eq!(run.transcript(), vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
    assert_eq!(kept_transcripts(&run), ["1-2.json", "1.json"]);
    let journal = run.journal();
    assert_eq!(
        run.events(),
        ["model", "tool", "rejected", "rejected", "end"]
    );
    assert_eq!(journal[2]["action"], "rollback");
    assert_eq!(journal[3]["action"], "reset");
    assert_eq!(journal[3]["kept"], "transcripts/1-2.json");
    assert_eq!(journal[4]["reason"], "failed");

    run.run_to_reply();
    assert_eq!(run.result(), "Recovered on restart.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 4);
    assert_eq!(inputs[3], vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);

    let fresh_rejected_on_restart = Run::start(vec![
        stream(&[call("c1", "printf 'bad-turn-1\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    fresh_rejected_on_restart.config_set("refusals_max", json!(1));
    let first = fresh_rejected_on_restart.run();
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(
        fresh_rejected_on_restart.transcript(),
        vec![user(TASK), user(NEUTRAL_RESET_NOTE)]
    );
    let second = fresh_rejected_on_restart.run();
    assert_eq!(second.status.code(), Some(1));
    let end = fresh_rejected_on_restart
        .journal()
        .pop()
        .expect("end event");
    assert_eq!(end["reason"], "rejected");
    assert_eq!(
        kept_transcripts(&fresh_rejected_on_restart),
        ["1-2.json", "1.json"]
    );

    let across_turns = Run::start(vec![
        stream(&[call("c1", "printf 'turn-1\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[call("c2", "printf 'turn-2\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Clean restart.")]),
    ]);
    across_turns.config_set("refusals_max", json!(1));
    let first = across_turns.run();
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(
        across_turns.transcript(),
        vec![user(TASK), user(NEUTRAL_RESET_NOTE)]
    );
    assert_eq!(kept_transcripts(&across_turns), ["1.json", "2.json"]);
    across_turns.run_to_reply();
    assert_eq!(across_turns.result(), "Clean restart.");
    assert_eq!(
        across_turns.inputs()[4],
        vec![user(TASK), user(NEUTRAL_RESET_NOTE)]
    );
}

#[test]
fn rolled_back_phase_persists_across_restart_and_escalates_directly_to_reset() {
    let run = Run::start(vec![
        stream(&[call("c1", "printf 'payload\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Status(503, json!({ "error": { "message": "temporary outage" } })),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Done after persisted escalation.")]),
    ]);
    run.config_set("retries", json!(0));
    let first = run.run();
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(kept_transcripts(&run), ["1.json"]);
    let state: Value = serde_json::from_slice(
        &std::fs::read(run.session.join("state/state.json")).expect("read state"),
    )
    .expect("state json");
    assert_eq!(state["phase"], json!({ "kind": "rolled_back" }));

    run.run_to_reply();
    assert_eq!(run.result(), "Done after persisted escalation.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 5);
    assert_eq!(output(&inputs[3][2]), ROLLBACK_OUTPUT_STUB);
    assert_eq!(inputs[4], vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
    assert_eq!(kept_transcripts(&run), ["1-2.json", "1.json"]);
    let rejected: Vec<Value> = run
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "rejected")
        .collect();
    assert_eq!(rejected.len(), 2);
    assert_eq!(rejected[0]["action"], "rollback");
    assert_eq!(rejected[1]["action"], "reset");
}

#[test]
fn corrupt_state_phase_last_accepted_len_past_accepted_is_rejected_cleanly() {
    let run = Run::start(vec![stream(&[message("Initial.")])]);
    run.run_to_reply();
    let state_path = run.session.join("state/state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&state_path).expect("read state"))
        .expect("state json");
    state["phase"] = json!({ "kind": "active", "last_accepted_len": 999 });
    std::fs::write(&state_path, state.to_string()).expect("write corrupt state");
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("last_accepted_len"),
        "expected clear corrupt state error, got: {stderr}"
    );
    assert_eq!(run.fake.requests().len(), 1);
}

#[test]
fn inbox_ignores_atomic_write_temp_files() {
    let run = Run::start(vec![
        stream(&[call("c1", "printf 'step1\\n'")]),
        stream(&[message("All good.")]),
    ]);
    std::fs::create_dir_all(run.session.join("inbox")).expect("create inbox");
    std::fs::write(
        run.session.join("inbox/.smenos-tmp-99999-0"),
        "partial abandoned atomic write",
    )
    .expect("write abandoned atomic temp");
    std::fs::write(
        run.session.join("inbox/1-leg_cap_warning.md"),
        "Real notice.",
    )
    .expect("write real notice");
    run.run_to_reply();
    assert_eq!(run.result(), "All good.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0], vec![user(TASK), user("Real notice.")]);
    assert!(
        !run.session.join("inbox/1-leg_cap_warning.md").exists(),
        "delivered notice must be removed"
    );
    assert!(
        run.session.join("inbox/.smenos-tmp-99999-0").exists(),
        "internal atomic-write staging file must be skipped by agent inbox delivery"
    );
}

#[test]
fn inbox_claim_reconciles_crash_between_transcript_save_and_inbox_unlink() {
    let sha256_hex = |bytes: &[u8]| -> String {
        use std::io::Write;
        let mut child = Command::new("sha256sum")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sha256sum");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(bytes)
            .expect("write bytes");
        let out = child.wait_with_output().expect("wait sha256sum");
        String::from_utf8_lossy(&out.stdout)[..64].to_owned()
    };

    let warning = "This leg has used 86% of its context window and resets at 100%, wiping your working directory; submit any verified work now with `submit <file>...`.\n";

    let committed = Run::start(vec![stream(&[message("Single warning delivered.")])]);
    std::fs::create_dir_all(committed.session.join("inbox")).expect("create inbox");
    std::fs::create_dir_all(committed.session.join("state")).expect("create state");
    let seeded_transcript = json!({
        "items": [user(TASK), user(warning)]
    });
    std::fs::write(
        committed.session.join("transcript.json"),
        seeded_transcript.to_string(),
    )
    .expect("write committed transcript");
    std::fs::write(
        committed.session.join("inbox/1-leg_cap_warning.md"),
        warning,
    )
    .expect("leave un-unlinked warning file");
    std::fs::write(
        committed.session.join("inbox/2-continues.md"),
        "The run continues.\n",
    )
    .expect("write subsequent continue notice");
    let committed_claim = json!({
        "committed_items_len": 2,
        "entries": [{
            "name": "1-leg_cap_warning.md",
            "sha256": sha256_hex(warning.as_bytes()),
        }],
    });
    std::fs::write(
        committed.session.join("state/inbox_claim.json"),
        committed_claim.to_string(),
    )
    .expect("write committed inbox claim");

    committed.run_to_reply();
    assert_eq!(committed.result(), "Single warning delivered.");
    let committed_inputs = committed.inputs();
    assert_eq!(committed_inputs.len(), 1);
    assert_eq!(
        committed_inputs[0],
        vec![user(TASK), user(warning), user("The run continues.\n")],
        "already-persisted warning must not be duplicated on restart"
    );
    assert!(
        !committed
            .session
            .join("inbox/1-leg_cap_warning.md")
            .exists()
    );
    assert!(!committed.session.join("state/inbox_claim.json").exists());

    let uncommitted = Run::start(vec![stream(&[message("Delivered after pre-save crash.")])]);
    std::fs::create_dir_all(uncommitted.session.join("inbox")).expect("create inbox");
    std::fs::create_dir_all(uncommitted.session.join("state")).expect("create state");
    let pre_transcript = json!({
        "items": [user(TASK)]
    });
    std::fs::write(
        uncommitted.session.join("transcript.json"),
        pre_transcript.to_string(),
    )
    .expect("write pre-crash transcript");
    std::fs::write(
        uncommitted.session.join("inbox/1-leg_cap_warning.md"),
        warning,
    )
    .expect("write warning file");
    let uncommitted_claim = json!({
        "committed_items_len": 2,
        "entries": [{
            "name": "1-leg_cap_warning.md",
            "sha256": sha256_hex(warning.as_bytes()),
        }],
    });
    std::fs::write(
        uncommitted.session.join("state/inbox_claim.json"),
        uncommitted_claim.to_string(),
    )
    .expect("write uncommitted inbox claim");

    uncommitted.run_to_reply();
    assert_eq!(uncommitted.result(), "Delivered after pre-save crash.");
    let uncommitted_inputs = uncommitted.inputs();
    assert_eq!(uncommitted_inputs.len(), 1);
    assert_eq!(uncommitted_inputs[0], vec![user(TASK), user(warning)]);
    assert!(
        !uncommitted
            .session
            .join("inbox/1-leg_cap_warning.md")
            .exists()
    );
    assert!(!uncommitted.session.join("state/inbox_claim.json").exists());
}

#[test]
fn openai_static_api_key_runs_without_refresh_and_rejects_expired_or_mixed_logins() {
    let valid_run = Run::start(vec![stream(&[message("OpenAI static key ok.")])]);
    valid_run.config_remove("auth_base");
    std::fs::write(
        valid_run.root.join("auth.json"),
        json!({ "provider": "openai-responses", "api_key": "sk-proj-static-test-key" }).to_string(),
    )
    .expect("write static openai api_key");
    valid_run.run_to_reply();
    assert_eq!(valid_run.result(), "OpenAI static key ok.");
    let requests = valid_run.fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/responses");
    assert_eq!(
        requests[0].header("authorization"),
        "Bearer sk-proj-static-test-key"
    );

    let lib_run = Run::start(vec![stream(&[message("Library run_session ok.")])]);
    std::fs::write(
        lib_run.root.join("auth.json"),
        json!({ "api_key": "sk-proj-lib-key", "expires_at": unix_seconds() + 3600 }).to_string(),
    )
    .expect("write static openai api_key with future expiry");
    assert_eq!(
        agent::run_session_cli(&lib_run.session),
        std::process::ExitCode::SUCCESS
    );
    assert_eq!(lib_run.result(), "Library run_session ok.");

    let expired_run = Run::start(vec![]);
    std::fs::write(
        expired_run.root.join("auth.json"),
        json!({ "api_key": "sk-proj-expired", "expires_at": 1 }).to_string(),
    )
    .expect("write expired static openai api_key");
    let expired_out = expired_run.run();
    assert_eq!(expired_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&expired_out.stderr).contains("has expired"),
        "{}",
        String::from_utf8_lossy(&expired_out.stderr)
    );
    assert!(expired_run.fake.requests().is_empty());

    for mixed in [
        json!({ "api_key": "sk-proj-1", "access_token": "tok" }),
        json!({ "api_key": "sk-proj-1", "refresh_token": "ref" }),
        json!({ "api_key": "sk-proj-1", "client_id": "cid" }),
    ] {
        let mixed_run = Run::start(vec![]);
        std::fs::write(mixed_run.root.join("auth.json"), mixed.to_string())
            .expect("write mixed auth");
        let mixed_out = mixed_run.run();
        assert_eq!(mixed_out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&mixed_out.stderr).contains("mixes api_key with OAuth"),
            "{}",
            String::from_utf8_lossy(&mixed_out.stderr)
        );
        assert!(mixed_run.fake.requests().is_empty());
    }
}
