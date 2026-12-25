use super::*;

pub(crate) const STATE_WAIT: Duration = Duration::from_secs(60);
pub(crate) const POLL_PAUSE: Duration = Duration::from_millis(10);
pub(crate) const PROBLEM: &str = "Find the smallest number.\n";
pub(crate) const BUILTIN_PROMPT: &str = include_str!("../../../agent/prompt.md");
pub(crate) const MINUTES: f64 = 1.0;
pub(crate) const BUDGET_DOLLARS: f64 = 10.0;
pub(crate) const JUDGE_TIME_LIMIT_SECONDS: u64 = 60;
pub(crate) const END_FACT: &str = "- Every agent is stopped when the run ends. Every submission whose files `submit` has copied by then and that was not retracted is still judged.\n";
pub(crate) const JUDGE: &str = r#"sub_id=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["submission_id"])'); n=$(cat answer); case "$n" in bad) echo '{"status":"invalid","feedback":"bad answer"}';; garbage) echo nonsense;; slow) sleep 100000;; where) echo "{\"status\":\"invalid\",\"feedback\":\"from $PACKAGE\"}";; gate) until [ -e "$PACKAGE/open" ]; do sleep 0.02; done; echo '{"status":"valid","score":1,"feedback":"ok"}';; hold\ *) set -f; set -- $n; touch "$PACKAGE/started-$2"; [ -d "$PACKAGE/public" ] && touch "$PACKAGE/public/started-$2"; until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done; echo "{\"status\":\"valid\",\"score\":$3,\"feedback\":\"ok\"}";; limit\ *) set -f; set -- $n; if [ -e "$PACKAGE/judge-limit" ]; then if [ -n "${3:-}" ]; then until [ -e "$PACKAGE/$3" ]; do sleep 0.02; done; fi; python3 -c 'import os,socket; p=os.environ["SMENOS_PROXY_SOCKET"]; os.chdir(os.path.dirname(p)); s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect("./"+os.path.basename(p)); s.sendall(b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"); s.recv(4096); s.close()'; cat "$PACKAGE/judge-limit" >&2; exit 3; fi; echo "{\"status\":\"valid\",\"score\":$2,\"feedback\":\"ok\"}";; fail) echo broken >&2; exit 7;; run) echo "{\"status\":\"invalid\",\"feedback\":\"run $(dirname "$SMENOS_BATON") $sub_id\"}";; withdraw\ *) set -f; set -- $n; echo "{\"status\":\"valid\",\"score\":$2,\"feedback\":\"ok\",\"withdraws\":$3}";; refute\ *) set -f; set -- $n; echo "{\"status\":\"invalid\",\"feedback\":\"refuted\",\"withdraws\":$2}";; *) echo "{\"status\":\"valid\",\"score\":$n,\"feedback\":\"ok\"}";; esac"#;
pub(crate) const FRONTIER_JUDGE: &str = r#"line=$(cat answer); case "$line" in hold\ *) rest=${line#hold }; gate=${rest%% *}; payload=${rest#* }; touch "$PACKAGE/started-$gate"; [ -d "$PACKAGE/public" ] && touch "$PACKAGE/public/started-$gate"; until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done; printf '%s\n' "$payload";; *) printf '%s\n' "$line";; esac"#;
pub(crate) const SCRIPT_HEAD: &str = r#"#!/bin/sh
session=$2
cd "$session/work" || exit 9
await() { until "$@" >/dev/null 2>&1; do sleep 0.02; done; }
judged() { results | grep -q "^$1	"; }
idle() { while :; do sleep 1; done; }
case "$SMENOS_AGENT" in
"#;
pub(crate) const SCRIPT_HEAD_FATAL_EXIT1: &str = r#"#!/bin/sh
session=$2
cd "$session/work" || exit 9
await() { until "$@" >/dev/null 2>&1; do sleep 0.02; done; }
judged() { results | grep -q "^$1	"; }
idle() { while :; do sleep 1; done; }
trap 'rc=$?; if [ "$rc" -eq 1 ] && [ -d "$session" ]; then printf '\''{"event":"end","reason":"failed","fatal":true}\n'\'' >> "$session/journal.jsonl"; fi; exit "$rc"' EXIT
case "$SMENOS_AGENT" in
"#;

pub(crate) static DIRECTORIES: AtomicU64 = AtomicU64::new(0);

pub(crate) struct Swarm {
    pub(crate) root: PathBuf,
    pub(crate) run: PathBuf,
    pub(crate) package: PathBuf,
    pub(crate) config: Value,
    pub(crate) judge_concurrency_val: u32,
    pub(crate) test_agent_program: Option<PathBuf>,
    pub(crate) test_continue_wait_seconds: Option<String>,
}

impl Drop for Swarm {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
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
        std::thread::sleep(POLL_PAUSE);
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
        child.kill().expect("kill swarm");
        panic!("swarm did not end");
    }
    status.expect("swarm exit status")
}

pub(crate) fn finished(mut child: Child) -> Output {
    exited(&mut child);
    child.wait_with_output().expect("read swarm's output")
}

pub(crate) fn signal(child: &Child, name: &str) {
    let status = Command::new("kill")
        .args(["-s", name, &child.id().to_string()])
        .status()
        .expect("run kill");
    assert!(status.success());
}

impl Swarm {
    pub(crate) fn new(agents: &[&str]) -> Self {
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
        let openai_account = root.join("smenos-config/accounts/openai");
        for directory in [&run, &package, &openai_account] {
            std::fs::create_dir_all(directory).expect("create a directory");
        }
        std::fs::write(package.join("brief.md"), PROBLEM).expect("write the brief");
        std::fs::write(
            openai_account.join("auth.json"),
            r#"{"provider":"openai-responses","api_key":"sk-test-default"}"#,
        )
        .expect("write the login");
        let mut script = SCRIPT_HEAD_FATAL_EXIT1.to_owned();
        for (index, body) in agents.iter().enumerate() {
            script.push_str(&format!("{})\n{body}\n;;\n", index + 1));
        }
        script.push_str("esac\n");
        let program = root.join("agent.sh");
        std::fs::write(
            &program,
            script.replace("$ROOT", &root.display().to_string()),
        )
        .expect("write the agent");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
            .expect("make the agent executable");
        let config = json!({
            "package": package,
            "agents": agents.len(),
            "model": "model-under-test",
            "reasoning_effort": "high",
            "minutes": MINUTES,
            "budget_dollars": BUDGET_DOLLARS,
            "sandbox": "none",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "api_base": "https://model.invalid",
            "bash_timeout_seconds": 60,
        });
        Self {
            root,
            run,
            package,
            config,
            judge_concurrency_val: 1,
            test_agent_program: Some(program),
            test_continue_wait_seconds: Some("0".to_owned()),
        }
        .judge_time_limit(JUDGE_TIME_LIMIT_SECONDS)
    }

    pub(crate) fn allow_restarts(self) -> Self {
        if let Some(program) = &self.test_agent_program {
            let current = read(program);
            let updated = current.replacen(SCRIPT_HEAD_FATAL_EXIT1, SCRIPT_HEAD, 1);
            std::fs::write(program, updated).expect("rewrite agent script without fatal trap");
        }
        self
    }

    pub(crate) fn add_account(&self, name: &str, contents: &str) -> PathBuf {
        let dir = self.root.join("smenos-config/accounts").join(name);
        std::fs::create_dir_all(&dir).expect("create account directory");
        let path = dir.join("auth.json");
        std::fs::write(&path, contents).expect("write account auth.json");
        path
    }

    pub(crate) fn with_continue_wait(mut self, seconds: Option<u64>) -> Self {
        self.test_continue_wait_seconds = seconds.map(|value| value.to_string());
        self
    }

    pub(crate) fn judge_time_limit(self, seconds: u64) -> Self {
        self.judge(seconds, "lower")
    }

    pub(crate) fn judge_direction(self, direction: &str) -> Self {
        self.judge(JUDGE_TIME_LIMIT_SECONDS, direction)
    }

    pub(crate) fn judge(self, seconds: u64, direction: &str) -> Self {
        let concurrency = self.judge_concurrency_val;
        self.manifest_json(json!({
            "objective": {
                "kind": "single-direction",
                "direction": direction,
            },
            "judge": {
                "sandbox": "none",
                "command": JUDGE,
                "concurrency": concurrency,
                "time_limit_seconds": seconds,
                "memory_bytes": 67108864,
            },
        }))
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

    pub(crate) fn judge_json(self, value: Value) -> Self {
        if let Some(obj) = value.as_object() {
            if obj.contains_key("judge") && obj["judge"].is_object() {
                return self.manifest_json(value);
            }
            let mut manifest = serde_json::Map::new();
            let mut judge_map = serde_json::Map::new();
            for (k, v) in obj {
                if k == "objective" || k == "roles" || k == "requires" || k == "referee" {
                    manifest.insert(k.clone(), v.clone());
                } else {
                    judge_map.insert(k.clone(), v.clone());
                }
            }
            if self.judge_concurrency_val != 1 && !judge_map.contains_key("concurrency") {
                judge_map.insert("concurrency".to_owned(), json!(self.judge_concurrency_val));
            }
            manifest.insert("judge".to_owned(), Value::Object(judge_map));
            return self.manifest_json(Value::Object(manifest));
        }
        self.manifest_json(value)
    }

    pub(crate) fn judge_concurrency(mut self, concurrency: u32) -> Self {
        self.judge_concurrency_val = concurrency;
        let path = self.package.join("manifest.json");
        if path.is_file()
            && let Ok(mut manifest) = serde_json::from_str::<Value>(&read(&path))
            && let Some(judge_obj) = manifest.get_mut("judge").and_then(Value::as_object_mut)
        {
            judge_obj.insert("concurrency".to_owned(), json!(concurrency));
            std::fs::write(&path, manifest.to_string()).expect("update manifest concurrency");
        }
        self
    }

    pub(crate) fn enable_judge_limit(self) -> Self {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind judge limit mock");
        let port = listener.local_addr().expect("judge limit addr").port();
        let pkg = self.package.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let pkg = pkg.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().unwrap_or(0);
                        }
                    }
                    if content_length > 0 {
                        let mut discard = vec![0u8; content_length];
                        let _ = reader.read_exact(&mut discard);
                    }
                    let limit_file = pkg.join("judge-limit");
                    let (status, reason, body) =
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
                            (402, "Payment Required", err_body)
                        } else {
                            (200, "OK", "{}".to_owned())
                        };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let mut writer = stream;
                    let _ = writer.write_all(resp.as_bytes());
                    let _ = writer.flush();
                });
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

    pub(crate) fn judge_metrics(self, metrics: Value) -> Self {
        let concurrency = self.judge_concurrency_val;
        self.manifest_json(json!({
            "objective": {
                "kind": "pareto-frontier",
                "metrics": metrics,
            },
            "judge": {
                "sandbox": "none",
                "command": FRONTIER_JUDGE,
                "concurrency": concurrency,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            },
        }))
    }

    pub(crate) fn judge_collection(self) -> Self {
        let concurrency = self.judge_concurrency_val;
        self.manifest_json(json!({
            "objective": {
                "kind": "catalog",
            },
            "judge": {
                "sandbox": "none",
                "command": FRONTIER_JUDGE,
                "concurrency": concurrency,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            },
        }))
    }

    pub(crate) fn with(mut self, key: &str, value: Value) -> Self {
        if key == "sandbox" && value == "bwrap" {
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

    pub(crate) fn command(&self, name: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_smenos"));
        command.env("SMENOS_CONFIG_DIR", self.root.join("smenos-config"));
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
        command.arg(name).arg(&self.run);
        command
    }

    pub(crate) fn config_write(&self) {
        std::fs::write(self.run.join("config.json"), self.config.to_string())
            .expect("write the configuration");
    }

    pub(crate) fn start(&self, name: &str) -> Child {
        self.config_write();
        self.command(name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start swarm")
    }

    pub(crate) fn spawn(&self) -> Child {
        self.start("run")
    }

    pub(crate) fn last_end(&self) -> Value {
        let last = self.events().pop().expect("an event");
        assert_eq!(last["event"], "end", "the end is the last event");
        last
    }

    pub(crate) fn continued(&self, reason: &str) {
        let output = finished(self.start("continue"));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("smenos: the run ended: {reason}\n"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success());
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
        let output = self.finish();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("smenos: the run ended: {reason}\n"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success());
        assert_eq!(self.end()["reason"], reason);
    }

    pub(crate) fn ended_failed(&self, reason: &str) {
        let output = self.finish();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("smenos: the run ended: {reason}\n"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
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
        let mut result: Value = serde_json::from_str(&read(
            &self.run.join(format!("results/{author}/{number}.json")),
        ))
        .expect("a result");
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

pub(crate) const MODEL_CALL: &str = r#"echo '{"event":"model","input_tokens":400000,"cached_input_tokens":200000,"output_tokens":100000}' >> "$session/journal.jsonl""#;

pub(crate) fn withdrawn(number: u64, agent: Value, measure: f64, withdrawn_by: u64) -> Value {
    let (leg, leg_number) = if agent.is_null() {
        (Value::Null, Value::Null)
    } else {
        (json!(1), json!(number))
    };
    json!({
        "number": number,
        "agent": agent,
        "leg": leg,
        "leg_number": leg_number,
        "files": ["answer"],
        "verdict": "valid",
        "measure": measure,
        "feedback": "ok",
        "withdrawn_by": withdrawn_by,
    })
}

pub(crate) fn record_file_names(swarm: &Swarm) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(swarm.run.join("record"))
        .expect("read the record")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .into_string()
                .expect("a name")
        })
        .collect();
    names.sort();
    names
}

pub(crate) fn exits(swarm: &Swarm) -> Vec<Value> {
    swarm
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["agent"], event["exit"], event["then"]]))
        .collect()
}

pub(crate) fn inbox_names(swarm: &Swarm, agent: u32) -> Vec<String> {
    std::fs::read_dir(swarm.run.join(format!("agents/{agent}/inbox")))
        .expect("read the inbox")
        .map(|entry| {
            entry
                .expect("an inbox entry")
                .file_name()
                .into_string()
                .expect("a UTF-8 name")
        })
        .collect()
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
    let (leg, leg_number) = if agent.is_null() {
        (Value::Null, Value::Null)
    } else {
        (json!(1), json!(number))
    };
    json!({
        "number": number,
        "agent": agent,
        "leg": leg,
        "leg_number": leg_number,
        "files": ["answer"],
        "verdict": "valid",
        "metrics": metrics,
        "feedback": notes,
        "withdrawn_by": withdrawn_by,
    })
}

pub(crate) fn with_short_socket_path<T>(socket_path: &Path, f: impl FnOnce(&Path) -> T) -> T {
    use std::os::fd::AsRawFd;
    let parent = socket_path.parent().expect("socket parent");
    let name = socket_path
        .file_name()
        .and_then(|value| value.to_str())
        .expect("socket filename");
    let dir = std::fs::File::open(parent).expect("open socket parent");
    let fd_dir = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    if fd_dir.exists() {
        f(&fd_dir.join(name))
    } else {
        f(socket_path)
    }
}

pub(crate) fn control_roundtrip(socket_path: &Path, payload: &[u8]) -> Value {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let mut stream = with_short_socket_path(socket_path, |path| {
        UnixStream::connect(path).expect("connect to control.sock")
    });
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");
    stream.write_all(payload).expect("write payload");
    stream.flush().expect("flush payload");
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .expect("read control reply");
    serde_json::from_str(&line)
        .unwrap_or_else(|error| panic!("invalid JSON reply {line:?}: {error}"))
}
