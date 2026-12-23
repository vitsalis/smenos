#![allow(clippy::expect_used)]

use serde_json::{Value, json};
use std::io::Read;
use std::num::NonZeroUsize;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const STATE_WAIT: Duration = Duration::from_secs(60);
const POLL_PAUSE: Duration = Duration::from_millis(10);
const PROBLEM: &str = "Find the smallest number.\n";
const PROMPT: &str = "You are a test agent.\n";
const MINUTES: f64 = 1.0;
const BUDGET_DOLLARS: f64 = 10.0;
const JUDGE_TIME_LIMIT_SECONDS: u64 = 60;
const END_FACT: &str = "- Every agent is stopped when the run ends. Every submission whose files `submit` has copied by then and that was not retracted is still judged.\n";
const JUDGE: &str = r#"n=$(cat answer); case "$n" in bad) echo '{"valid":false,"notes":"bad answer"}';; garbage) echo nonsense;; slow) sleep 100000;; where) echo "{\"valid\":false,\"notes\":\"from $PACKAGE\"}";; gate) until [ -e "$PACKAGE/open" ]; do sleep 0.02; done; echo '{"valid":true,"measure":1,"notes":"ok"}';; hold\ *) set -f; set -- $n; touch "$PACKAGE/started-$2"; until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done; echo "{\"valid\":true,\"measure\":$3,\"notes\":\"ok\"}";; limit\ *) set -f; set -- $n; if [ -e "$PACKAGE/judge-limit" ]; then if [ -n "${3:-}" ]; then until [ -e "$PACKAGE/$3" ]; do sleep 0.02; done; fi; cat "$PACKAGE/judge-limit" >&2; exit 3; fi; echo "{\"valid\":true,\"measure\":$2,\"notes\":\"ok\"}";; fail) echo broken >&2; exit 7;; run) echo "{\"valid\":false,\"notes\":\"run $SMENOS_RUN $SMENOS_SUBMISSION\"}";; withdraw\ *) set -f; set -- $n; echo "{\"valid\":true,\"measure\":$2,\"notes\":\"ok\",\"withdraws\":$3}";; refute\ *) set -f; set -- $n; echo "{\"valid\":false,\"notes\":\"refuted\",\"withdraws\":$2}";; *) echo "{\"valid\":true,\"measure\":$n,\"notes\":\"ok\"}";; esac"#;
const FRONTIER_JUDGE: &str = r#"line=$(cat answer); case "$line" in hold\ *) rest=${line#hold }; gate=${rest%% *}; payload=${rest#* }; touch "$PACKAGE/started-$gate"; until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done; printf '%s\n' "$payload";; *) printf '%s\n' "$line";; esac"#;
const SCRIPT_HEAD: &str = r#"#!/bin/sh
session=$2
cd "$session/work" || exit 9
await() { until "$@" >/dev/null 2>&1; do sleep 0.02; done; }
judged() { results | grep -q "^$1	"; }
idle() { while :; do sleep 1; done; }
case "$SMENOS_AGENT" in
"#;

static DIRECTORIES: AtomicU64 = AtomicU64::new(0);

struct Swarm {
    root: PathBuf,
    run: PathBuf,
    package: PathBuf,
    config: Value,
}

impl Drop for Swarm {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + STATE_WAIT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(POLL_PAUSE);
    }
}

fn swarm_command() -> Command {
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

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn cpus() -> usize {
    std::thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(1)
}

fn exited(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + STATE_WAIT;
    loop {
        if let Some(status) = child.try_wait().expect("wait for swarm") {
            return status;
        }
        if Instant::now() >= deadline {
            child.kill().expect("kill swarm");
            panic!("swarm did not end");
        }
        std::thread::sleep(POLL_PAUSE);
    }
}

fn finished(mut child: Child) -> Output {
    exited(&mut child);
    child.wait_with_output().expect("read swarm's output")
}

fn signal(child: &Child, name: &str) {
    let status = Command::new("kill")
        .args(["-s", name, &child.id().to_string()])
        .status()
        .expect("run kill");
    assert!(status.success());
}

impl Swarm {
    fn new(agents: &[&str]) -> Self {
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
        for directory in [&run, &package, &root.join("auth")] {
            std::fs::create_dir_all(directory).expect("create a directory");
        }
        std::fs::write(package.join("problem.md"), PROBLEM).expect("write the problem");
        std::fs::write(root.join("prompt.md"), PROMPT).expect("write the prompt");
        std::fs::write(root.join("auth/auth.json"), "{}").expect("write the login");
        let mut script = SCRIPT_HEAD.to_owned();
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
            "agent_program": program,
            "agent_prompt": root.join("prompt.md"),
            "auth_file": root.join("auth/auth.json"),
            "sandbox": "none",
            "restarts_max": 0,
            "continue_minutes_min": 0,
            "continue_wait_seconds": 0,
            "judge_concurrency": 1,
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "api_base": "http://model.invalid",
            "bash_timeout_seconds": 60,
        });
        Self {
            root,
            run,
            package,
            config,
        }
        .judge_time_limit(JUDGE_TIME_LIMIT_SECONDS)
    }

    fn judge_time_limit(self, seconds: u64) -> Self {
        self.judge(seconds, "lower")
    }

    fn judge_direction(self, direction: &str) -> Self {
        self.judge(JUDGE_TIME_LIMIT_SECONDS, direction)
    }

    fn judge(self, seconds: u64, direction: &str) -> Self {
        self.judge_json(json!({
            "command": JUDGE,
            "objective": {
                "kind": "single-direction",
                "direction": direction,
            },
            "time_limit_seconds": seconds,
            "memory_bytes": 67108864,
        }))
    }

    fn judge_json(self, value: Value) -> Self {
        std::fs::write(self.package.join("judge.json"), value.to_string())
            .expect("write the judge");
        self
    }

    fn judge_metrics(self, metrics: Value) -> Self {
        self.judge_json(json!({
            "command": FRONTIER_JUDGE,
            "objective": {
                "kind": "pareto-frontier",
                "metrics": metrics,
            },
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": 67108864,
        }))
    }

    fn judge_collection(self) -> Self {
        self.judge_json(json!({
            "command": FRONTIER_JUDGE,
            "objective": {
                "kind": "catalog",
            },
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": 67108864,
        }))
    }

    fn with(mut self, key: &str, value: Value) -> Self {
        self.config[key] = value;
        self
    }

    fn starting_record(self, answer: &str) -> Self {
        std::fs::create_dir_all(self.package.join("record")).expect("create the record");
        std::fs::write(self.package.join("record/answer"), answer).expect("write the record");
        self
    }

    fn brief(&self, name: &str, text: &[u8]) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, text).expect("write a brief");
        path
    }

    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_smenos"));
        command
            .env("SMENOS_CONFIG_DIR", self.root.join("smenos-config"))
            .arg(name)
            .arg(&self.run);
        command
    }

    fn config_write(&self) {
        std::fs::write(self.run.join("config.json"), self.config.to_string())
            .expect("write the configuration");
    }

    fn start(&self, name: &str) -> Child {
        self.config_write();
        self.command(name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start swarm")
    }

    fn spawn(&self) -> Child {
        self.start("run")
    }

    fn last_end(&self) -> Value {
        let last = self.events().pop().expect("an event");
        assert_eq!(last["event"], "end", "the end is the last event");
        last
    }

    fn continued(&self, reason: &str) {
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

    fn refuses(&self, name: &str, arguments: &[&str]) -> String {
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

    fn replace(&self, agent: u32) -> String {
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

    fn names(&self) -> Vec<String> {
        self.events()
            .iter()
            .map(|event| event["event"].as_str().expect("a name").to_owned())
            .collect()
    }

    fn agent_starts(&self) -> Vec<Value> {
        let mut starts: Vec<Value> = self
            .events_named("agent_start")
            .iter()
            .map(|event| json!([event["agent"], event["start"]]))
            .collect();
        starts.sort_by_key(|start| (start[0].as_u64(), start[1].as_u64()));
        starts
    }

    fn finish(&self) -> Output {
        finished(self.spawn())
    }

    fn ended(&self, reason: &str) {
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

    fn refused(&self) -> String {
        let output = self.finish();
        assert_eq!(output.status.code(), Some(1));
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    fn events(&self) -> Vec<Value> {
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

    fn events_named(&self, name: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|event| event["event"] == name)
            .collect()
    }

    fn end(&self) -> Value {
        let ends = self.events_named("end");
        assert_eq!(ends.len(), 1, "one end event");
        assert_eq!(
            self.events().last().expect("an event")["event"],
            "end",
            "the end is the last event"
        );
        ends[0].clone()
    }

    fn wait_end(&self, reason: &str) {
        wait_for("the end of the run", || {
            !self.events_named("end").is_empty()
        });
        assert_eq!(self.end()["reason"], reason);
    }

    fn result(&self, author: &str, number: u64) -> Value {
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

    fn work(&self, agent: u32, name: &str) -> PathBuf {
        self.run.join(format!("agents/{agent}/work/{name}"))
    }

    fn status(&self) -> String {
        let output = self.command("status").output().expect("run status");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("a text table")
    }
}

fn valid_leg(number: u64, agent: Value, leg: Value, leg_number: Value, measure: f64) -> Value {
    json!({
        "number": number,
        "agent": agent,
        "leg": leg,
        "leg_number": leg_number,
        "files": ["answer"],
        "verdict": "valid",
        "measure": measure,
        "notes": "ok",
    })
}

fn valid(number: u64, agent: Value, measure: f64) -> Value {
    let (leg, leg_number) = if agent.is_null() {
        (Value::Null, Value::Null)
    } else {
        (json!(1), json!(number))
    };
    valid_leg(number, agent, leg, leg_number, measure)
}

fn invalid_notes(result: &Value) -> &str {
    assert_eq!(result["verdict"], "invalid");
    assert!(result.get("measure").is_none());
    result["notes"].as_str().expect("notes")
}

#[test]
fn a_better_submission_becomes_the_record_and_a_worse_or_invalid_one_does_not() {
    let swarm = Swarm::new(&[r#"
for answer in 5 7 bad 3; do echo "$answer" > answer; submit answer >> submitted; done
await judged 4
results > listing
exit 1"#])
    .with("max_pending_per_agent", json!(4));
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "submitted")), "1\n2\n3\n4\n");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(swarm.result("1", 2), valid(2, json!(1), 7.0));
    assert_eq!(invalid_notes(&swarm.result("1", 3)), "bad answer");
    assert_eq!(swarm.result("1", 4), valid(4, json!(1), 3.0));
    assert_eq!(read(&swarm.run.join("results/1/2/answer")), "7\n");
    assert_eq!(read(&swarm.run.join("record/answer")), "3\n");
    let records: Vec<u64> = swarm
        .events_named("record")
        .iter()
        .map(|event| event["number"].as_u64().expect("a number"))
        .collect();
    assert_eq!(records, [1, 4]);
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         4\tvalid\t3\trecord\t\"ok\"\n\
         3\tinvalid (scientific)\t-\t-\t\"bad answer\"\n\
         2\tvalid\t7\t-\t\"ok\"\n\
         1\tvalid\t5\t-\t\"ok\"\n"
    );
    let status = swarm.status();
    assert!(status.starts_with("run\tended: agents_ended\n"), "{status}");
    assert!(status.contains("\nspend\t$0.00 / $10.00\n"), "{status}");
    assert!(status.contains("\nsubmissions\t4\n"), "{status}");
    assert!(
        status.contains("\nrecord\tresult 4, agent 1, measure 3\n"),
        "{status}"
    );
    assert!(
        status.ends_with(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t4\t3\t3\t-\tnone\n"
        ),
        "{status}"
    );
}

#[test]
fn a_starting_record_is_result_zero_and_holds_until_beaten() {
    let swarm = Swarm::new(&[r#"
echo 9 > answer; submit answer
echo 10 > answer; submit answer
await judged 2
results > listing
exit 1"#])
    .starting_record("9\n")
    .with("max_pending_per_agent", json!(2));
    swarm.ended("agents_ended");
    assert_eq!(swarm.result("package", 0), valid(0, Value::Null, 9.0));
    assert_eq!(swarm.events_named("record").len(), 1);
    assert_eq!(read(&swarm.run.join("record/answer")), "9\n");
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         2\tvalid\t10\t-\t\"ok\"\n\
         1\tvalid\t9\t-\t\"ok\"\n"
    );
    let status = swarm.status();
    assert!(
        status.contains(
            "\nsubmissions\t2\n\
             record\tresult 0, agent package, measure 9\n"
        ),
        "{status}"
    );
    assert!(
        status.contains("\n1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t2\t2\t9\t"),
        "{status}"
    );
}

#[test]
fn the_end_of_the_run_is_set_after_the_starting_record_is_judged() {
    let swarm = Swarm::new(&["exit 1"]).starting_record("gate\n");
    let child = swarm.spawn();
    wait_for("the starting record's judge", || {
        swarm.run.join("results/package/0/answer").exists()
    });
    assert!(!swarm.run.join("agents").exists());
    assert!(!swarm.run.join("journal.jsonl").exists());
    std::fs::write(swarm.package.join("open"), "").expect("open the gate");
    finished(child);
    assert_eq!(swarm.end()["reason"], "agents_ended");
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    assert!(!task.contains("UTC"), "{task}");
}

#[test]
fn a_starting_record_the_judge_rejects_refuses_the_run() {
    let swarm = Swarm::new(&["exit 1"]).starting_record("bad\n");
    let error = swarm.refused();
    assert!(
        error.contains("the judge does not accept the package's starting record (bad answer); fix"),
        "{error}"
    );
    assert!(!swarm.run.join("journal.jsonl").exists());
    std::fs::write(swarm.package.join("record/answer"), "9\n").expect("fix the record");
    swarm.ended("agents_ended");
}

#[test]
fn a_malformed_verdict_a_judge_timeout_and_a_failing_judge_are_invalid_with_a_reason() {
    let swarm = Swarm::new(&[r#"
for answer in garbage slow fail 6; do echo "$answer" > answer; submit answer; done
await judged 4
exit 1"#])
    .judge_time_limit(1)
    .with("max_pending_per_agent", json!(4));
    swarm.ended("agents_ended");
    let malformed = swarm.result("1", 1);
    assert!(
        invalid_notes(&malformed).starts_with("the judge's last line is not a JSON line such as"),
        "{malformed}"
    );
    assert!(
        invalid_notes(&malformed).ends_with(": nonsense"),
        "{malformed}"
    );
    assert_eq!(
        invalid_notes(&swarm.result("1", 2)),
        "the judge ran past its time limit of 1 s (time_limit_seconds in judge.json)"
    );
    assert_eq!(
        invalid_notes(&swarm.result("1", 3)),
        "the judge exited with status 7: broken"
    );
    assert_eq!(swarm.result("1", 4), valid(4, json!(1), 6.0));
    assert_eq!(read(&swarm.run.join("record/answer")), "6\n");
}

fn withdrawn(number: u64, agent: Value, measure: f64, withdrawn_by: u64) -> Value {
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
        "verdict": "withdrawn",
        "measure": measure,
        "notes": "ok",
        "withdrawn_by": withdrawn_by,
    })
}

fn record_file_names(swarm: &Swarm) -> Vec<String> {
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

#[test]
fn a_judge_withdraws_earlier_results_and_the_record_is_found_again() {
    let swarm = Swarm::new(&[r#"
for answer in 5 7 3 "refute [3]" "withdraw 6 [1]" run; do echo "$answer" > answer; submit answer >> submitted; done
await judged 6
results > listing
exit 1"#])
    .with("max_pending_per_agent", json!(6));
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "submitted")), "1\n2\n3\n4\n5\n6\n");
    assert_eq!(swarm.result("1", 1), withdrawn(1, json!(1), 5.0, 5));
    assert_eq!(swarm.result("1", 2), valid(2, json!(1), 7.0));
    assert_eq!(swarm.result("1", 3), withdrawn(3, json!(1), 3.0, 4));
    assert_eq!(invalid_notes(&swarm.result("1", 4)), "refuted");
    assert_eq!(swarm.result("1", 5), valid(5, json!(1), 6.0));
    let changes: Vec<Value> = swarm
        .events()
        .into_iter()
        .filter(|event| event["event"] == "withdrawn" || event["event"] == "record")
        .map(|mut event| {
            event
                .as_object_mut()
                .expect("an event object")
                .remove("at")
                .expect("a time");
            event
        })
        .collect();
    assert_eq!(
        changes,
        [
            json!({"event": "record", "number": 1, "agent": 1, "measure": 5.0}),
            json!({"event": "record", "number": 3, "agent": 1, "measure": 3.0}),
            json!({"event": "withdrawn", "number": 3, "agent": 1, "withdrawn_by": 4}),
            json!({"event": "record", "number": 1, "agent": 1, "measure": 5.0}),
            json!({"event": "withdrawn", "number": 1, "agent": 1, "withdrawn_by": 5}),
            json!({"event": "record", "number": 5, "agent": 1, "measure": 6.0}),
        ]
    );
    assert!(swarm.events_named("record_none").is_empty());
    assert_eq!(read(&swarm.run.join("record/answer")), "withdraw 6 [1]\n");
    assert_eq!(
        read(&swarm.work(1, "listing")),
        format!(
            "number\tverdict\tmeasure\trecord\tnotes\n\
             6\tinvalid (scientific)\t-\t-\t\"run {} 6\"\n\
             5\tvalid\t6\trecord\t\"ok\"\n\
             4\tinvalid (scientific)\t-\t-\t\"refuted\"\n\
             3\twithdrawn\t3\t-\t\"ok\"\n\
             2\tvalid\t7\t-\t\"ok\"\n\
             1\twithdrawn\t5\t-\t\"ok\"\n",
            swarm.run.display()
        )
    );
    let status = swarm.status();
    assert!(
        status.contains(
            "\nsubmissions\t6\n\
             record\tresult 5, agent 1, measure 6\n"
        ),
        "{status}"
    );
    assert!(
        status.contains("\n1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t6\t2\t6\t"),
        "{status}"
    );
}

#[test]
fn when_no_valid_result_is_left_there_is_no_record_until_the_next_valid_one() {
    let swarm = Swarm::new(&[
        r#"
echo "refute [0]" > answer; submit answer
await test -e $ROOT/go
echo 12 > answer; submit answer
await test -e $ROOT/two-heard
exit 1"#,
        r#"
await test -e $ROOT/go
await test -e "$SMENOS_RUN/record/record.json"
cp "$SMENOS_RUN/record/record.json" seen_record.json
touch $ROOT/two-heard
exit 1"#,
    ])
    .starting_record("9\n");
    let child = swarm.spawn();
    wait_for("the record to be withdrawn", || {
        !swarm.events_named("record_none").is_empty()
    });
    assert_eq!(
        swarm.result("package", 0),
        withdrawn(0, Value::Null, 9.0, 1)
    );
    assert_eq!(record_file_names(&swarm), Vec::<String>::new());
    let status = swarm.status();
    assert!(
        status.contains("\nsubmissions\t1\nrecord\tnone\n"),
        "{status}"
    );
    std::fs::write(swarm.root.join("go"), "").expect("let agent 1 go on");
    finished(child);
    assert_eq!(swarm.end()["reason"], "agents_ended");
    let changes: Vec<String> = swarm
        .events()
        .iter()
        .filter_map(|event| {
            let name = event["event"].as_str().expect("an event name");
            ["record", "withdrawn", "record_none"]
                .contains(&name)
                .then(|| format!("{name} {}", event["number"]))
        })
        .collect();
    assert_eq!(
        changes,
        ["record 0", "withdrawn 0", "record_none null", "record 2"]
    );
    assert_eq!(swarm.result("1", 2), valid(2, json!(1), 12.0));
    assert_eq!(record_file_names(&swarm), ["answer", "record.json"]);
    assert_eq!(read(&swarm.run.join("record/answer")), "12\n");
    let seen_record: Value =
        serde_json::from_str(&read(&swarm.work(2, "seen_record.json"))).expect("seen record.json");
    assert_eq!(seen_record, json!({"id": 2, "measure": 12.0}));
    assert!(inbox_names(&swarm, 2).is_empty());
    let one_inbox = inbox_names(&swarm, 1);
    assert!(
        one_inbox
            .iter()
            .all(|name| !name.contains("withdrawn") && !name.contains("record")),
        "{one_inbox:?}"
    );
    assert!(
        one_inbox.iter().any(|name| name.ends_with("-result-1.md")),
        "{one_inbox:?}"
    );
    assert!(
        one_inbox.iter().any(|name| name.ends_with("-result-2.md")),
        "{one_inbox:?}"
    );
    let status = swarm.status();
    assert!(
        status.contains("\nrecord\tresult 2, agent 1, measure 12\n"),
        "{status}"
    );
}

#[test]
fn a_wrong_withdraws_list_makes_the_judgment_invalid_and_withdraws_nothing() {
    let swarm = Swarm::new(&[r#"
for answer in 5 bad "withdraw 1 [9]" "withdraw 1 [4]" "withdraw 1 [2]" "withdraw 1 [1,1]" \
    "withdraw 1 [1.5]" "withdraw 1 7" "refute [1,2]" "refute [1]" "refute [1]"; do
    echo "$answer" > answer; submit answer
done
await judged 11
exit 1"#]);
    swarm.ended("agents_ended");
    for (number, why) in [
        (3, "there is no result 9"),
        (4, "4 is the submission being judged"),
        (5, "result 2 is invalid"),
        (6, "it names 1 twice"),
        (7, "1.5 is not a submission number"),
        (8, "it is 7, which is not a list"),
        (9, "result 2 is invalid"),
        (11, "result 1 was already withdrawn by submission 10"),
    ] {
        assert_eq!(
            invalid_notes(&swarm.result("1", number)),
            format!(
                "the judge's `withdraws` is wrong: {why}; it lists the numbers of earlier results that are valid, each once"
            )
        );
    }
    assert_eq!(invalid_notes(&swarm.result("1", 10)), "refuted");
    assert_eq!(swarm.result("1", 1), withdrawn(1, json!(1), 5.0, 10));
    let withdrawn_by: Vec<u64> = swarm
        .events_named("withdrawn")
        .iter()
        .map(|event| event["withdrawn_by"].as_u64().expect("a number"))
        .collect();
    assert_eq!(withdrawn_by, [10]);
    let events: Vec<Value> = swarm.events();
    let position = |name: &str, number: u64| {
        events
            .iter()
            .position(|event| event["event"] == name && event["number"] == number)
            .expect("the event")
    };
    assert_eq!(swarm.events_named("record").len(), 1);
    assert!(position("result", 9) < position("withdrawn", 1));
    assert_eq!(swarm.events_named("record_none").len(), 1);
    assert_eq!(record_file_names(&swarm), Vec::<String>::new());
}

#[test]
fn a_starting_record_that_withdraws_refuses_the_run() {
    let swarm = Swarm::new(&["exit 1"]).starting_record("withdraw 9 [0]\n");
    let error = swarm.refused();
    assert!(
        error.contains(
            "the judge does not accept the package's starting record (the judge's `withdraws` is wrong: 0 is the submission being judged; it lists"
        ),
        "{error}"
    );
    assert!(!swarm.run.join("journal.jsonl").exists());
}

#[test]
fn submit_returns_the_number_at_once_and_delivers_the_verdict_to_the_inbox() {
    let swarm = Swarm::new(&[r#"
echo gate > answer
submit answer > submitted
touch returned
verdict() { ls "$session"/inbox/*-result-1.md; }
await verdict
cat "$session"/inbox/*-result-1.md > inbox_verdict
results > listing
exit 1"#]);
    let child = swarm.spawn();
    wait_for("submit to return with the number", || {
        swarm.work(1, "returned").exists()
    });
    assert_eq!(read(&swarm.work(1, "submitted")), "1\n");
    assert!(!swarm.run.join("results/1/1.json").exists());
    assert_eq!(inbox_names(&swarm, 1), Vec::<String>::new());
    std::fs::write(swarm.package.join("open"), "").expect("open the gate");
    finished(child);
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert_eq!(
        read(&swarm.work(1, "inbox_verdict")),
        "Submission 1 is valid (record): measure 1. Notes: \"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         1\tvalid\t1\trecord\t\"ok\"\n"
    );
}

#[test]
fn an_invalid_submission_verdict_arrives_in_the_submitting_agents_inbox() {
    let swarm = Swarm::new(&[r#"
echo bad > answer
submit answer > submitted
verdict() { ls "$session"/inbox/*-result-1.md; }
await verdict
cat "$session"/inbox/*-result-1.md > inbox_verdict
exit 1"#]);
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "submitted")), "1\n");
    assert_eq!(
        read(&swarm.work(1, "inbox_verdict")),
        "Submission 1 is invalid (scientific). Notes: \"bad answer\"\n"
    );
}

#[test]
fn a_valid_non_record_submission_verdict_arrives_without_record_in_the_inbox() {
    let swarm = Swarm::new(&[r#"
echo 5 > answer
submit answer > /dev/null
verdict1() { ls "$session"/inbox/*-result-1.md; }
await verdict1
cat "$session"/inbox/*-result-1.md > first
echo 7 > answer
submit answer > /dev/null
verdict2() { ls "$session"/inbox/*-result-2.md; }
await verdict2
cat "$session"/inbox/*-result-2.md > second
exit 1"#]);
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "first")),
        "Submission 1 is valid (record): measure 5. Notes: \"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(1, "second")),
        "Submission 2 is valid: measure 7. Notes: \"ok\"\n"
    );
}

#[test]
fn a_withdrawn_results_author_is_notified_in_its_inbox() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer
submit answer > /dev/null
await judged 1
touch $ROOT/one-judged
notice() { ls "$session"/inbox/*-withdrawn-1.md; }
await notice
cat "$session"/inbox/*-withdrawn-1.md > withdrawn_notice
exit 1"#,
        r#"
await test -e $ROOT/one-judged
echo "refute [1]" > answer
submit answer > /dev/null
verdict() { ls "$session"/inbox/*-result-1.md; }
await verdict
cat "$session"/inbox/*-result-1.md > verdict
exit 1"#,
    ]);
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "withdrawn_notice")),
        "Submission 1 was withdrawn.\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict")),
        "Submission 1 is invalid (scientific). Notes: \"refuted\"\n"
    );
    let two_inbox = inbox_names(&swarm, 2);
    assert!(
        two_inbox.iter().all(|name| !name.contains("withdrawn")),
        "{two_inbox:?}"
    );
}

#[test]
fn a_submission_that_cannot_be_judged_is_refused_with_what_to_do() {
    let swarm = Swarm::new(&[r#"
mkdir folder other; echo 1 > answer; echo 2 > other/answer
submit 2> none
submit absent 2> missing
submit folder 2> folder-refused
submit answer other/answer 2> twice
mkdir -p "$SMENOS_RUN/submit/1/by-hand/nested"
await judged 1
exit 1"#]);
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "none")),
        "smenos: no file was named; use `submit <file>...`\n"
    );
    assert!(read(&swarm.work(1, "missing")).ends_with("; name files that exist\n"));
    assert_eq!(
        read(&swarm.work(1, "folder-refused")),
        "smenos: folder is not a regular file; name each file to submit\n"
    );
    assert_eq!(
        read(&swarm.work(1, "twice")),
        "smenos: two files are named answer; the judge gets the files by name in one directory, so rename one\n"
    );
    let result = swarm.result("1", 1);
    let notes = invalid_notes(&result);
    assert!(
        notes.starts_with("the submission was not judged: nested in "),
        "{notes}"
    );
    assert!(
        notes.ends_with("is not a regular file; send regular files with `submit <file>...`"),
        "{notes}"
    );
    assert!(
        swarm
            .run
            .join("record")
            .read_dir()
            .expect("the record")
            .next()
            .is_none()
    );
}

#[test]
fn sharing_none_hides_the_results_and_the_record_of_others() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer; submit answer
await judged 1
touch $ROOT/one-judged
await test -e $ROOT/two-listed
results > listing
exit 1"#,
        r#"
await test -e $ROOT/one-judged
echo 4 > answer; submit answer
await judged 1
results > listing
touch $ROOT/two-listed
exit 1"#,
    ])
    .with("isolated", json!(true));
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n1\tvalid\t5\trecord\t\"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n1\tvalid\t4\trecord\t\"ok\"\n"
    );
    assert!(!swarm.run.join("shared").exists());
    assert_eq!(
        read(&swarm.run.join("agents/2/task.md")),
        format!(
            "Find the smallest number.\n\n## Facts\n\n\
             - The problem package is in {}.\n\
             - Commands start in {}. Keep your files there.\n\
             - `submit <file>...` sends files to the judge as one submission, prints its number and returns at once (if you already have an unstarted queued submission, it is automatically retracted and replaced); the verdict arrives in your inbox and is listed by `results`.\n\
             - `retract <n>` retracts one of your own unstarted queued submissions from this leg before judging begins; `submit --replaces <n> <file>...` queues a new submission and retracts `<n>` if still unstarted.\n\
             - `results` lists your settled submissions from this leg, newest first.\n\
             {}\
             - A reply without a tool call does not end your work: a message then tells you to continue.\n\
             - Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it.\n\
             - The machine has {} CPUs.\n",
            swarm.package.display(),
            swarm.run.join("agents/2/work").display(),
            END_FACT,
            cpus()
        )
    );
}

#[test]
fn sharing_none_verdict_inbox_does_not_leak_another_agents_better_record() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer; submit answer > /dev/null
verdict1() { ls "$session"/inbox/*-result-1.md; }
await verdict1
cat "$session"/inbox/*-result-1.md > verdict1
touch $ROOT/one-judged
exit 1"#,
        r#"
await test -e $ROOT/one-judged
echo 10 > answer; submit answer > /dev/null
verdict1() { ls "$session"/inbox/*-result-1.md; }
await verdict1
cat "$session"/inbox/*-result-1.md > verdict1
echo 7 > answer; submit answer > /dev/null
verdict2() { ls "$session"/inbox/*-result-2.md; }
await verdict2
cat "$session"/inbox/*-result-2.md > verdict2
exit 1"#,
    ])
    .starting_record("8\n")
    .with("isolated", json!(true));
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "verdict1")),
        "Submission 1 is valid (record): measure 5. Notes: \"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict1")),
        "Submission 1 is valid: measure 10. Notes: \"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict2")),
        "Submission 2 is valid (record): measure 7. Notes: \"ok\"\n"
    );
    assert_eq!(read(&swarm.run.join("record/answer")), "5\n");
}

#[test]
fn record_news_arrives_in_the_other_inboxes() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer; submit answer
await test -e $ROOT/two-heard
exit 1"#,
        r#"
await test -e "$SMENOS_RUN/record/record.json"
cp "$SMENOS_RUN/record/record.json" seen_record.json
cat "$SMENOS_RUN/record/answer" > seen
results > listing
touch $ROOT/two-heard
exit 1"#,
    ]);
    swarm.ended("agents_ended");
    let seen_record: Value =
        serde_json::from_str(&read(&swarm.work(2, "seen_record.json"))).expect("record.json");
    assert_eq!(seen_record, json!({"id": 1, "measure": 5.0}));
    assert_eq!(read(&swarm.work(2, "seen")), "5\n");
    assert_eq!(
        read(&swarm.work(2, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n"
    );
    assert!(!swarm.run.join("shared").exists());
    assert!(inbox_names(&swarm, 2).is_empty());
    let one_inbox = inbox_names(&swarm, 1);
    assert_eq!(one_inbox.len(), 1, "{one_inbox:?}");
    assert!(one_inbox[0].ends_with("-result-1.md"), "{one_inbox:?}");
    assert_eq!(read(&swarm.run.join("agents/1/prompt.md")), PROMPT);
    assert_eq!(
        read(&swarm.run.join("agents/1/task.md")),
        format!(
            "Find the smallest number.\n\n## Facts\n\n\
             - The problem package is in {}.\n\
             - Commands start in {}. Keep your files there.\n\
             - `submit <file>...` sends files to the judge as one submission, prints its number and returns at once (if you already have an unstarted queued submission, it is automatically retracted and replaced); the verdict arrives in your inbox and is listed by `results`.\n\
             - `retract <n>` retracts one of your own unstarted queued submissions from this leg before judging begins; `submit --replaces <n> <file>...` queues a new submission and retracts `<n>` if still unstarted.\n\
             - `results` lists your settled submissions from this leg, newest first.\n\
             {}\
             - A reply without a tool call does not end your work: a message then tells you to continue.\n\
             - Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it.\n\
             - The current record metadata (record.json) and winning files are read-only in {}.\n\
             - The machine has {} CPUs.\n",
            swarm.package.display(),
            swarm.run.join("agents/1/work").display(),
            END_FACT,
            swarm.run.join("record").display(),
            cpus()
        )
    );
    let config: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/config.json"))).expect("a config");
    assert_eq!(
        config,
        json!({
            "model": "model-under-test",
            "reasoning_effort": "high",
            "workdir": "work",
            "auth_file": swarm.root.join("auth/auth.json"),
            "api_base": "http://model.invalid",
            "bash_timeout_seconds": 60,
            "bash_timeout_seconds_max": 300,
            "bash_output_bytes_max": 40000,
            "context_window_tokens": 272000,
            "model_call_seconds_max": 900,
            "retries": 3,
            "retry_wait_seconds": 10,
            "refusals_max": 3,
        })
    );
}

#[test]
fn a_wrong_configuration_is_refused_with_what_to_do() {
    for (key, value, expected) in [
        (
            "record_news",
            json!(true),
            "unknown field `record_news`; remove it",
        ),
        (
            "sharing",
            json!("ledger"),
            "unknown field `sharing`; remove it",
        ),
        ("package", json!("package"), "cannot use the package"),
        ("agents", json!(0), "agents is 0; give at least one agent"),
        (
            "judge_concurrency",
            json!(0),
            "judge_concurrency is 0; give at least one",
        ),
        (
            "minutes",
            json!(0),
            "minutes is 0; give a number above zero",
        ),
        (
            "sandbox",
            json!("chroot"),
            "unknown variant `chroot`, expected `bwrap` or `none`",
        ),
        (
            "workdir",
            json!("elsewhere"),
            "workdir is set for each agent by the supervisor; remove it",
        ),
        ("operating_principle", json!("principle.md"), "cannot read"),
        (
            "roles",
            json!([]),
            "roles is empty; omit roles or give at least one role",
        ),
        (
            "roles",
            json!([{"name": "", "count": 1, "brief": "/tmp/brief.md"}]),
            "a role has an empty name",
        ),
        (
            "roles",
            json!([{"name": "-", "count": 1, "brief": "/tmp/brief.md"}]),
            "role name \"-\" is reserved",
        ),
        (
            "roles",
            json!([{"name": "scout one", "count": 1, "brief": "/tmp/brief.md"}]),
            "whitespace or control",
        ),
        (
            "roles",
            json!([{"name": "scout\tone", "count": 1, "brief": "/tmp/brief.md"}]),
            "whitespace or control",
        ),
        (
            "roles",
            json!([{"name": "scout\none", "count": 1, "brief": "/tmp/brief.md"}]),
            "whitespace or control",
        ),
        (
            "roles",
            json!([{"name": "scout\x1fone", "count": 1, "brief": "/tmp/brief.md"}]),
            "whitespace or control",
        ),
        (
            "roles",
            json!([{"name": "scout", "count": 0, "brief": "/tmp/brief.md"}]),
            "role \"scout\" has count 0; give at least one",
        ),
        (
            "roles",
            json!([{"name": "scout", "count": 1, "brief": "brief.md"}]),
            "cannot read",
        ),
        (
            "roles",
            json!([{"name": "scout", "count": 1, "brief": "/tmp/brief.md", "extra": true}]),
            "unknown field `extra`",
        ),
        (
            "continue_minutes_min",
            json!(-0.5),
            "continue_minutes_min is -0.5; give minutes, zero or more",
        ),
        (
            "continue_minutes_min",
            json!("2"),
            "continue_minutes_min is \"2\"; give minutes, zero or more",
        ),
        (
            "continue_minutes_min",
            Value::Null,
            "continue_minutes_min is null; give minutes, zero or more",
        ),
        (
            "end_warning_minutes",
            json!(-0.5),
            "end_warning_minutes is -0.5; give minutes, zero or more",
        ),
        (
            "end_warning_minutes",
            json!("2"),
            "end_warning_minutes is \"2\"; give minutes, zero or more",
        ),
        (
            "end_warning_minutes",
            Value::Null,
            "end_warning_minutes is null; give minutes, zero or more",
        ),
        (
            "restart_window_minutes",
            json!(0),
            "restart_window_minutes is 0; give minutes above zero",
        ),
        (
            "restart_window_minutes",
            json!(-0.5),
            "restart_window_minutes is -0.5; give minutes above zero",
        ),
        (
            "restart_window_minutes",
            json!("60"),
            "restart_window_minutes is \"60\"; give minutes above zero",
        ),
        (
            "restart_window_minutes",
            Value::Null,
            "restart_window_minutes is null; give minutes above zero",
        ),
        (
            "restart_window_minutes",
            json!(1e308),
            "give minutes above zero",
        ),
        (
            "restart_window_minutes",
            json!(1e-320),
            "give minutes above zero",
        ),
        (
            "agent_memory_bytes",
            json!(0),
            "agent_memory_bytes is 0; give bytes above zero",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).with(key, value);
        let error = swarm.refused();
        assert!(error.contains(expected), "{error}");
        assert!(!swarm.run.join("journal.jsonl").exists());
    }
    let mut swarm = Swarm::new(&["exit 1"]);
    swarm
        .config
        .as_object_mut()
        .expect("a config object")
        .remove("model");
    let error = swarm.refused();
    assert!(error.contains("missing field `model`"), "{error}");
    assert!(!swarm.run.join("journal.jsonl").exists());
}

#[test]
fn each_agent_gets_its_role_in_task_journal_and_status() {
    let swarm = Swarm::new(&["exit 1", "exit 1", "exit 1", "exit 1"]);
    let explorer = swarm.brief("explorer.md", b"\n  Try primes first.\n\n\n");
    let builder = swarm.brief("builder.md", b"Try squares first.\nThen cubes.");
    let explorer_two = swarm.brief("explorer-two.md", b"Try powers of two.\n");
    let swarm = swarm.with(
        "roles",
        json!([
            { "name": "explorer", "count": 2, "brief": explorer },
            { "name": "builder", "count": 1, "brief": builder },
            { "name": "explorer", "count": 1, "brief": explorer_two },
        ]),
    );
    swarm.ended("agents_ended");
    for (agent, role, own, other) in [
        (1, "explorer", "Try primes first.", "Try squares first."),
        (2, "explorer", "Try primes first.", "Try powers of two."),
        (
            3,
            "builder",
            "Try squares first.\nThen cubes.",
            "Try primes first.",
        ),
        (4, "explorer", "Try powers of two.", "Try squares first."),
    ] {
        let task = read(&swarm.run.join(format!("agents/{agent}/task.md")));
        assert!(!task.contains("You are agent"), "{task}");
        assert!(!task.contains(&format!("role: {role}")), "{task}");
        assert!(
            task.ends_with(&format!(
                "- The current record metadata (record.json) and winning files are read-only in {}.\n- The machine has {} CPUs.\n\n## Brief\n\n{own}\n",
                swarm.run.join("record").display(),
                cpus()
            )),
            "{task}"
        );
        assert!(task.contains(END_FACT), "{task}");
        assert!(!task.contains(other), "{task}");
        let config: Value = serde_json::from_str(&read(
            &swarm.run.join(format!("agents/{agent}/config.json")),
        ))
        .expect("agent config");
        assert!(config.get("roles").is_none(), "{config}");
    }
    let starts = swarm.events_named("start");
    assert_eq!(starts.len(), 1);
    assert_eq!(
        starts[0]["roles"],
        json!(["explorer", "explorer", "builder", "explorer"])
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\texplorer\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             2\texplorer\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             3\tbuilder\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             4\texplorer\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );
}

#[test]
fn role_counts_that_do_not_sum_to_agents_are_refused_before_any_agent_starts() {
    for (roles, expected) in [
        (
            vec![("scout", 1_u32)],
            "the total role count is 1 but agents is 2; make the role counts sum to agents",
        ),
        (
            vec![("scout", 2_u32), ("builder", 1_u32)],
            "the total role count is 3 but agents is 2; make the role counts sum to agents",
        ),
        (
            vec![("scout", u32::MAX), ("builder", 1_u32)],
            "the total role count is 4294967296 but agents is 2; make the role counts sum to agents",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1", "exit 1"]);
        let brief = swarm.brief("one.md", b"Try primes first.\n");
        let roles_json: Vec<Value> = roles
            .into_iter()
            .map(|(name, count)| json!({ "name": name, "count": count, "brief": brief }))
            .collect();
        let swarm = swarm.with("roles", Value::Array(roles_json));
        let error = swarm.refused();
        assert!(error.contains(expected), "{error}");
        assert!(!swarm.run.join("agents").exists());
        assert!(!swarm.run.join("journal.jsonl").exists());
    }
}

#[test]
fn a_role_brief_that_is_not_readable_text_is_refused() {
    for (contents, expected) in [
        (
            None,
            "cannot read BRIEF: No such file or directory (os error 2); give role \"scout\" a readable UTF-8 brief",
        ),
        (
            Some(&b"\xff\xfe"[..]),
            "BRIEF is not UTF-8 text; give role \"scout\" a readable UTF-8 brief",
        ),
        (
            Some(&b" \n\t\n"[..]),
            "BRIEF is blank; write the brief of role \"scout\" in it",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]);
        let path = swarm.root.join("brief.md");
        if let Some(contents) = contents {
            std::fs::write(&path, contents).expect("write the brief");
        }
        let swarm = swarm.with(
            "roles",
            json!([{ "name": "scout", "count": 1, "brief": path }]),
        );
        let error = swarm.refused();
        let expected = expected.replace("BRIEF", &path.display().to_string());
        assert!(error.contains(&expected), "{error}");
        assert!(!swarm.run.join("agents").exists());
        assert!(!swarm.run.join("journal.jsonl").exists());
    }
}

#[test]
fn operating_principle_is_included_in_every_agents_task_before_brief() {
    let swarm = Swarm::new(&["exit 1", "exit 1"]);
    let principle = swarm.brief(
        "principle.md",
        b"\n  Verify every claim before submitting.\nKeep notes concise.\n\n",
    );
    let swarm = swarm.with("operating_principle", json!(principle));
    swarm.ended("agents_ended");
    for agent in [1, 2] {
        let task = read(&swarm.run.join(format!("agents/{agent}/task.md")));
        assert!(!task.contains("You are agent"), "{task}");
        assert!(
            task.ends_with(&format!(
                "- The current record metadata (record.json) and winning files are read-only in {}.\n- The machine has {} CPUs.\n\n## Operating principle\n\nVerify every claim before submitting.\nKeep notes concise.\n",
                swarm.run.join("record").display(),
                cpus()
            )),
            "{task}"
        );
        assert!(task.contains(END_FACT), "{task}");
        assert!(!task.contains("## Brief"), "{task}");
        let config = read(&swarm.run.join(format!("agents/{agent}/config.json")));
        assert!(!config.contains("operating_principle"), "{config}");
    }

    let swarm = Swarm::new(&["exit 1", "exit 1"]);
    let principle = swarm.brief("principle.md", b"  Check edge cases.\n");
    let brief_one = swarm.brief("one.md", b"Try primes first.\n");
    let brief_two = swarm.brief("two.md", b"Try squares first.\n");
    let swarm = swarm.with("operating_principle", json!(principle)).with(
        "roles",
        json!([
            { "name": "explorer", "count": 1, "brief": brief_one },
            { "name": "builder", "count": 1, "brief": brief_two },
        ]),
    );
    swarm.ended("agents_ended");
    for (agent, role, own, other) in [
        (1, "explorer", "Try primes first.", "Try squares first."),
        (2, "builder", "Try squares first.", "Try primes first."),
    ] {
        let task = read(&swarm.run.join(format!("agents/{agent}/task.md")));
        assert!(!task.contains("You are agent"), "{task}");
        assert!(!task.contains(&format!("role: {role}")), "{task}");
        assert!(
            task.ends_with(&format!(
                "- The current record metadata (record.json) and winning files are read-only in {}.\n- The machine has {} CPUs.\n\n## Operating principle\n\nCheck edge cases.\n\n## Brief\n\n{own}\n",
                swarm.run.join("record").display(),
                cpus()
            )),
            "{task}"
        );
        assert!(!task.contains(other), "{task}");
        let config: Value = serde_json::from_str(&read(
            &swarm.run.join(format!("agents/{agent}/config.json")),
        ))
        .expect("agent config");
        assert!(config.get("operating_principle").is_none(), "{config}");
        assert!(config.get("roles").is_none(), "{config}");
    }
}

#[test]
fn an_operating_principle_that_is_not_a_readable_text_is_refused() {
    for (contents, expected) in [
        (
            None,
            "cannot read PRINCIPLE: No such file or directory (os error 2); give operating_principle a readable UTF-8 file",
        ),
        (
            Some(&b"\xff\xfe"[..]),
            "PRINCIPLE is not UTF-8 text; give operating_principle a readable UTF-8 file",
        ),
        (
            Some(&b" \n\t\n"[..]),
            "PRINCIPLE is blank; write the operating principle in it",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]);
        let path = swarm.root.join("principle.md");
        if let Some(contents) = contents {
            std::fs::write(&path, contents).expect("write the operating principle");
        }
        let swarm = swarm.with("operating_principle", json!(path));
        let error = swarm.refused();
        let expected = expected.replace("PRINCIPLE", &path.display().to_string());
        assert!(error.contains(&expected), "{error}");
        assert!(!swarm.run.join("agents").exists());
        assert!(!swarm.run.join("journal.jsonl").exists());
    }
}

#[test]
fn an_agent_that_replies_is_continued_on_the_same_session() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
[ "$(wc -l < starts)" -eq 1 ] && exit 0
cat "$session"/inbox/*-continue.md > continued
exit 1"#]);
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "continued")), "Continue.\n");
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    let then: Vec<Value> = swarm
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(then, [json!([0, "continue"]), json!([1, "ended"])]);
    let exits = swarm.events_named("agent_exit");
    assert!(exits[0].get("output_last_line").is_none());
    assert_eq!(exits[1].get("output_last_line"), Some(&Value::Null));
    assert_eq!(swarm.events_named("agent_start").len(), 2);
}

fn exits(swarm: &Swarm) -> Vec<Value> {
    swarm
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["agent"], event["exit"], event["then"]]))
        .collect()
}

fn inbox_names(swarm: &Swarm, agent: u32) -> Vec<String> {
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

#[test]
fn a_reply_with_more_than_the_bound_left_is_continued() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
[ "$(wc -l < starts)" -eq 1 ] && exit 0
ls "$session"/inbox > inbox
exit 1"#])
    .with("continue_minutes_min", json!(0.5));
    swarm.ended("agents_ended");
    assert_eq!(
        exits(&swarm),
        [json!([1, 0, "continue"]), json!([1, 1, "ended"])]
    );
    assert!(read(&swarm.work(1, "inbox")).ends_with("-continue.md\n"));
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.contains(&format!(
            "{END_FACT}- A reply without a tool call does not end your work: a message then tells you to continue, until the last 0.5 min of the run.\n- Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it.\n- The current record metadata (record.json) and winning files are read-only in"
        )),
        "{task}"
    );
}

#[test]
fn a_reply_inside_the_bound_is_not_continued_and_the_agent_stays_finished() {
    let swarm = Swarm::new(&[
        "echo start >> starts; echo 'Final report.'; exit 0",
        "touch $ROOT/two-started; idle",
    ])
    .with("continue_minutes_min", json!(1.5))
    .with("restarts_max", json!(2));
    let mut child = swarm.spawn();
    wait_for("the reply of agent 1", || !exits(&swarm).is_empty());
    wait_for("agent 2", || swarm.root.join("two-started").exists());
    let exit = &swarm.events_named("agent_exit")[0];
    assert_eq!(exit["then"], "finished");
    assert!(exit.get("output_last_line").is_none());
    let status = swarm.status();
    assert!(status.starts_with("run\trunning\n"), "{status}");
    assert!(
        status.ends_with(
            "1\t-\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n\
             2\t-\trunning\t1\t$0.00\t0\t0\t-\t0m\t-\n"
        ),
        "{status}"
    );
    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");
    assert_eq!(exits(&swarm), [json!([1, 0, "finished"])]);
    assert_eq!(swarm.events_named("agent_start").len(), 2);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    assert_eq!(inbox_names(&swarm, 1), Vec::<String>::new());
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.contains(&format!(
            "{END_FACT}- A reply without a tool call ends your work: no message tells you to continue.\n- Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it.\n- The current record metadata (record.json) and winning files are read-only in"
        )),
        "{task}"
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\t-\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n\
             2\t-\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{status}"
    );
}

#[test]
fn the_run_ends_when_every_agent_is_finished_or_failed_and_one_finished() {
    let swarm = Swarm::new(&[
        "echo 4 > answer; submit answer > /dev/null; exit 0",
        "exit 0",
        "echo broken >&2; exit 1",
    ])
    .with("continue_minutes_min", json!(1.5));
    swarm.ended("agents_finished");
    let mut ended = exits(&swarm);
    ended.sort_by_key(|exit| exit[0].as_u64());
    assert_eq!(
        ended,
        [
            json!([1, 0, "finished"]),
            json!([2, 0, "finished"]),
            json!([3, 1, "ended"])
        ]
    );
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 4.0));
    let status = swarm.status();
    assert!(
        status.starts_with("run\tended: agents_finished\n"),
        "{status}"
    );
    assert!(
        status.ends_with(
            "1\t-\tfinished\t1\t$0.00\t1\t1\t4\t-\t-\n\
             2\t-\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n\
             3\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\t\"broken\"\n"
        ),
        "{status}"
    );
}

#[test]
fn a_failure_inside_the_bound_is_still_restarted() {
    let swarm = Swarm::new(&["echo start >> starts; exit 5"])
        .with("continue_minutes_min", json!(1.5))
        .with("restarts_max", json!(1));
    swarm.ended("agents_ended");
    assert_eq!(
        exits(&swarm),
        [json!([1, 5, "restart"]), json!([1, 5, "ended"])]
    );
}

#[test]
fn with_the_bound_at_zero_a_reply_is_continued_until_the_end() {
    let swarm = Swarm::new(&["exit 0"]).with("minutes", json!(0.02));
    swarm.ended("time");
    let ended = exits(&swarm);
    assert!(!ended.is_empty());
    for exit in &ended {
        assert_eq!(exit, &json!([1, 0, "continue"]));
    }
    let starts = swarm
        .events_named("agent_start")
        .iter()
        .filter(|event| event["agent"] == 1)
        .count();
    assert_eq!(starts, ended.len() + 1);
}

#[test]
fn an_agent_that_fails_is_restarted_up_to_the_bound() {
    let swarm = Swarm::new(&["echo start >> starts; exit 5"]).with("restarts_max", json!(2));
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "starts")), "start\nstart\nstart\n");
    let then: Vec<Value> = swarm
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        then,
        [
            json!([5, "restart"]),
            json!([5, "restart"]),
            json!([5, "ended"])
        ]
    );
    let status = swarm.status();
    assert!(
        status.ends_with("1\t-\tended: exit 5 after 2 restarts\t3\t$0.00\t0\t0\t-\t-\tnone\n"),
        "{status}"
    );
}

#[test]
fn an_agent_that_fails_leaves_its_last_line_in_the_journal_and_the_status() {
    let swarm = Swarm::new(&[r#"
echo earlier
printf 'agent: the\tconfiguration is "wrong"\n\n  \n' >&2
exit 1"#]);
    swarm.ended("agents_ended");
    let exits = swarm.events_named("agent_exit");
    assert_eq!(exits.len(), 1);
    assert_eq!(
        exits[0]["output_last_line"],
        "agent: the\tconfiguration is \"wrong\""
    );
    assert!(swarm.end().get("output_last_line").is_none());
    let status = swarm.status();
    assert!(status.starts_with("run\tended: agents_ended\n"), "{status}");
    assert!(
        status.ends_with(
            "1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\t\"agent: the\\tconfiguration is \\\"wrong\\\"\"\n"
        ),
        "{status}"
    );
}

#[test]
fn a_restarted_agents_exit_carries_the_line_of_the_start_that_failed() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1) echo first >&2;;
3) printf third >&2;;
esac
exit 1"#])
    .with("restarts_max", json!(2));
    swarm.ended("agents_ended");
    let lines: Vec<Value> = swarm
        .events_named("agent_exit")
        .iter()
        .map(|event| event["output_last_line"].clone())
        .collect();
    assert_eq!(lines, [json!("first"), Value::Null, json!("third")]);
    assert_eq!(read(&swarm.run.join("agents/1/output")), "first\nthird");
    let status = swarm.status();
    assert!(
        status.ends_with("1\t-\tended: exit 1 after 2 restarts\t3\t$0.00\t0\t0\t-\t-\t\"third\"\n"),
        "{status}"
    );
}

#[test]
fn an_agent_that_fails_without_a_word_is_shown_as_such() {
    let swarm = Swarm::new(&["exit 1", "echo; exit 1"]);
    swarm.ended("agents_ended");
    let exits = swarm.events_named("agent_exit");
    assert_eq!(exits.len(), 2);
    for exit in &exits {
        assert!(exit.get("output_last_line").is_some_and(Value::is_null));
    }
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             2\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );
}

#[test]
fn a_usage_limit_stops_the_whole_run() {
    let swarm = Swarm::new(&[
        "await test -e $ROOT/two-started; exit 3",
        "touch $ROOT/two-started; idle",
    ])
    .with("restarts_max", json!(2));
    swarm.ended("usage_limit");
    assert_eq!(swarm.events_named("agent_start").len(), 2);
    let status = swarm.status();
    assert!(
        status.starts_with("run\tended: usage_limit\tnone\n"),
        "{status}"
    );
    assert!(
        status.ends_with(
            "1\t-\tended: usage limit\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             2\t-\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{status}"
    );
    let end = swarm.end();
    assert_eq!(end["agent"], 1);
    assert_eq!(end["output_last_line"], Value::Null);
}

#[test]
fn a_usage_limit_ends_the_run_with_what_the_agent_said() {
    let swarm = Swarm::new(&[
        "idle",
        r#"echo 'agent: the limit is reached: "try again later"' >&2; exit 3"#,
    ]);
    swarm.ended("usage_limit");
    let line = "agent: the limit is reached: \"try again later\"";
    let exits = swarm.events_named("agent_exit");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0]["then"], "usage_limit");
    assert_eq!(exits[0]["output_last_line"], line);
    let end = swarm.end();
    assert_eq!(end["agent"], 2);
    assert_eq!(end["output_last_line"], line);
    let status = swarm.status();
    assert!(
        status.starts_with(&format!("run\tended: usage_limit\t{}\n", json!(line))),
        "{status}"
    );
    assert!(
        status.ends_with(&format!(
            "1\t-\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n\
             2\t-\tended: usage limit\t1\t$0.00\t0\t0\t-\t-\t{}\n",
            json!(line)
        )),
        "{status}"
    );
}

#[test]
fn the_budget_stops_the_run() {
    let swarm = Swarm::new(&[r#"
echo 'not an event' >> "$session/journal.jsonl"
echo '{"event":"tool","command":"ls"}' >> "$session/journal.jsonl"
echo '{"event":"model","input_tokens":400000,"cached_input_tokens":200000,"output_tokens":100000}' >> "$session/journal.jsonl"
touch $ROOT/half
await test -e $ROOT/half-seen
echo '{"event":"model","input_tokens":400000,"cached_input_tokens":200000,"output_tokens":100000}' >> "$session/journal.jsonl"
idle"#])
    .with("budget_dollars", json!(1.0));
    let child = swarm.spawn();
    wait_for("the first spend", || swarm.root.join("half").exists());
    wait_for("the spend in status", || {
        swarm.status().contains("\nspend\t$0.50 / $1.00\n")
    });
    assert!(swarm.status().starts_with("run\trunning\n"));
    std::fs::write(swarm.root.join("half-seen"), "").expect("release the agent");
    let output = finished(child);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: budget\n"
    );
    assert_eq!(swarm.end()["spend_dollars"], 1.0);
    let rejected = swarm.events_named("agent_journal_rejected");
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["agent"], 1);
    assert!(
        rejected[0]["error"]
            .as_str()
            .expect("an error")
            .ends_with(": not an event")
    );
    assert!(swarm.status().contains("\nspend\t$1.00 / $1.00\n"));
}

#[test]
fn the_time_limit_stops_the_run() {
    let swarm = Swarm::new(&["idle"]).with("minutes", json!(0.01));
    swarm.ended("time");
    assert!(
        swarm
            .status()
            .ends_with("1\t-\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n")
    );
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
}

#[test]
fn an_end_warning_arrives_once_when_the_threshold_is_reached_and_not_before() {
    let swarm = Swarm::new(&["ls \"$session/inbox\" > inbox; exit 1"])
        .with("minutes", json!(1.0))
        .with("end_warning_minutes", json!(0.5));
    swarm.ended("agents_ended");
    assert!(swarm.events_named("end_warning").is_empty());
    assert_eq!(read(&swarm.work(1, "inbox")), "");
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.contains(&format!(
            "{END_FACT}- A message arrives in your inbox when 0.5 min of the run are left.\n"
        )),
        "{task}"
    );
    assert!(!task.contains("UTC"), "{task}");

    let swarm = Swarm::new(&["ls \"$session/inbox\" > before; idle", "exit 0"])
        .with("minutes", json!(0.04))
        .with("end_warning_minutes", json!(0.01))
        .with("continue_minutes_min", json!(1.0));
    swarm.ended("time");
    assert_eq!(read(&swarm.work(1, "before")), "");
    let warnings = swarm.events_named("end_warning");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["minutes_left"], 1);
    let names = inbox_names(&swarm, 1);
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names[0].ends_with("-end_warning.md"), "{names:?}");
    assert_eq!(
        read(&swarm.run.join(format!("agents/1/inbox/{}", names[0]))),
        "The run ends in 1 min.\n"
    );
    assert_eq!(inbox_names(&swarm, 2), Vec::<String>::new());
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.contains(&format!(
            "{END_FACT}- A message arrives in your inbox when 0.01 min of the run are left.\n"
        )),
        "{task}"
    );
    assert!(!task.contains("UTC"), "{task}");

    let swarm = Swarm::new(&[r#"
warned() { ls "$session"/inbox/*-end_warning.md; }
await warned
cat "$session"/inbox/*-end_warning.md > warning
echo 5 > answer; submit answer > /dev/null
exit 1"#])
    .with("minutes", json!(1.5))
    .with("end_warning_minutes", json!(1.499));
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "warning")), "The run ends in 2 min.\n");
    let warnings = swarm.events_named("end_warning");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["minutes_left"], 2);
    let warning_files: Vec<String> = inbox_names(&swarm, 1)
        .into_iter()
        .filter(|name| name.ends_with("-end_warning.md"))
        .collect();
    assert_eq!(warning_files.len(), 1, "{warning_files:?}");
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.contains(&format!(
            "{END_FACT}- A message arrives in your inbox when 1.499 min of the run are left.\n"
        )),
        "{task}"
    );
    assert!(!task.contains("UTC"), "{task}");
}

#[test]
fn with_end_warning_at_zero_no_warning_is_sent_or_promised() {
    let swarm = Swarm::new(&["idle"])
        .with("minutes", json!(0.01))
        .with("end_warning_minutes", json!(0));
    swarm.ended("time");
    assert!(swarm.events_named("end_warning").is_empty());
    assert_eq!(inbox_names(&swarm, 1), Vec::<String>::new());
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    assert!(!task.contains("A message arrives in your inbox"), "{task}");
    assert!(!task.contains("UTC"), "{task}");
}

#[test]
fn a_continued_part_sends_its_own_end_warning() {
    let swarm = Swarm::new(&[r#"
warned() { ls "$session"/inbox/*-end_warning.md; }
await warned
cat "$session"/inbox/*-end_warning.md > warning
rm "$session"/inbox/*-end_warning.md
exit 1"#])
    .with("minutes", json!(1.5))
    .with("end_warning_minutes", json!(1.499));
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "warning")), "The run ends in 2 min.\n");
    let warnings = swarm.events_named("end_warning");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["minutes_left"], 2);
    let swarm = swarm
        .with("minutes", json!(0.5))
        .with("end_warning_minutes", json!(0.499));
    swarm.continued("agents_ended");
    assert_eq!(read(&swarm.work(1, "warning")), "The run ends in 1 min.\n");
    let warnings = swarm.events_named("end_warning");
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert_eq!(warnings[0]["minutes_left"], 2);
    assert_eq!(warnings[1]["minutes_left"], 1);
    let names = swarm.names();
    let second_start = names
        .iter()
        .rposition(|name| name == "start")
        .expect("the second start");
    let second_warning = names
        .iter()
        .rposition(|name| name == "end_warning")
        .expect("the second end_warning");
    assert!(second_start < second_warning, "{names:?}");
}

#[test]
fn an_interrupt_or_a_termination_stops_the_run_after_judging_what_was_submitted() {
    for name in ["INT", "TERM"] {
        let swarm = Swarm::new(&["echo gate > answer; submit answer > number; idle"]);
        let child = swarm.spawn();
        wait_for("the submission", || {
            swarm.work(1, "number").exists() && read(&swarm.work(1, "number")) == "1\n"
        });
        signal(&child, name);
        let mut child = child;
        assert!(exited(&mut child).signal().is_some());
        std::fs::write(swarm.package.join("open"), "").expect("open the gate");
        swarm.wait_end("interrupted");
        assert_eq!(swarm.result("1", 1), valid(1, json!(1), 1.0));
        assert_eq!(read(&swarm.run.join("record/answer")), "gate\n");
    }
}

#[test]
fn a_second_supervisor_and_a_second_run_are_refused() {
    let swarm = Swarm::new(&["touch started; idle"]);
    let child = swarm.spawn();
    wait_for("the agent", || swarm.work(1, "started").exists());
    let error = swarm.refused();
    assert!(error.contains("a supervisor is already running"), "{error}");
    assert!(swarm.events_named("end").is_empty());
    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
    wait_for("the supervisor's exit", || {
        swarm.refused().contains(
            "already ran; continue it with `smenos continue`, or start a new run in a new directory",
        )
    });
    assert_eq!(swarm.events_named("start").len(), 1);
}

#[test]
fn under_bwrap_an_agent_is_confined_and_what_it_started_ends_with_the_run() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer; submit answer; await judged 1
echo where > answer; submit answer; await judged 2
ls /package > package
cat /package/problem.md > problem
grep 'problem package' "$session/task.md" > fact
for target in "$SMENOS_RUN/results/1/9.json" "$SMENOS_RUN/results/forged" "$SMENOS_RUN/record/answer" "$SMENOS_RUN/record/record.json" "$SMENOS_RUN/shared/note" "$SMENOS_RUN/agents/2/work/forged" "$ROOT/forged" "$SMENOS_RUN/forged" /forged /home/forged /dev/forged /run/forged; do
  (echo forged > "$target") 2>/dev/null && echo "$target" >> written
done
(mkdir -p "$ROOT/elsewhere/work") 2>/dev/null && echo "$ROOT/elsewhere/work" >> written
(echo forged > "$ROOT/forged") 2> outside
echo forged >> "$SMENOS_RUN/journal.jsonl"
grep 'Commands start in' "$session/task.md" > start
pwd > where
echo kept > "$session/home/kept"
echo shared > /dev/shm/segment
cat /dev/shm/segment > segment
ls "$SMENOS_RUN/agents" > agents
cat "$ROOT/secret" > secret 2>/dev/null
cat "$SMENOS_RUN/record/answer" > record
echo scratch > /tmp/scratch
results > listing
mkfifo fifo
setsid sh -c 'exec 3> fifo; touch detached; sleep 100000' &
await test -e detached
touch done
idle"#,
        r#"
await test -e "$SMENOS_RUN/record/record.json"
cat "$SMENOS_RUN/record/answer" > seen_record
ls /tmp > tmp
touch done
idle"#,
    ])
    .with("sandbox", json!("bwrap"));
    std::fs::write(swarm.root.join("secret"), "secret\n").expect("write a secret");
    let child = swarm.spawn();
    wait_for("the fifo", || swarm.work(1, "fifo").exists());
    let fifo = swarm.work(1, "fifo");
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = std::fs::File::open(fifo).and_then(|mut file| file.read_to_end(&mut bytes));
        let _ = sender.send(read.is_ok());
    });
    wait_for("both agents", || {
        swarm.work(1, "done").exists() && swarm.work(2, "done").exists()
    });
    assert!(
        receiver.try_recv().is_err(),
        "the detached process holds the fifo"
    );
    assert!(
        !swarm.work(1, "written").exists(),
        "{}",
        read(&swarm.work(1, "written"))
    );
    assert!(
        read(&swarm.work(1, "outside")).contains("Read-only file system"),
        "{}",
        read(&swarm.work(1, "outside"))
    );
    assert_eq!(
        read(&swarm.work(1, "start")),
        format!(
            "- Commands start in {}. Keep your files there or in /tmp.\n",
            swarm.run.join("agents/1/work").display()
        )
    );
    assert_eq!(
        read(&swarm.work(1, "where")),
        format!("{}\n", swarm.run.join("agents/1/work").display())
    );
    assert_eq!(read(&swarm.run.join("agents/1/home/kept")), "kept\n");
    assert_eq!(read(&swarm.work(1, "segment")), "shared\n");
    assert_eq!(read(&swarm.work(1, "agents")), "1\n");
    assert_eq!(read(&swarm.work(1, "package")), "judge.json\nproblem.md\n");
    assert_eq!(
        read(&swarm.work(1, "fact")),
        "- The problem package is in /package.\n"
    );
    assert_eq!(read(&swarm.work(1, "problem")), PROBLEM);
    assert_eq!(
        swarm.result("1", 2)["notes"],
        format!("from {}", swarm.package.display())
    );
    assert_eq!(read(&swarm.work(1, "secret")), "");
    assert_eq!(read(&swarm.work(1, "record")), "5\n");
    assert_eq!(
        read(&swarm.work(1, "listing")),
        format!(
            "number\tverdict\tmeasure\trecord\tnotes\n\
             2\tinvalid (scientific)\t-\t-\t\"from {}\"\n\
             1\tvalid\t5\trecord\t\"ok\"\n",
            swarm.package.display()
        )
    );
    assert_eq!(read(&swarm.work(2, "seen_record")), "5\n");
    assert_eq!(read(&swarm.work(2, "tmp")), "");
    assert_eq!(read(&swarm.run.join("record/answer")), "5\n");
    assert!(!swarm.root.join("forged").exists());
    assert!(!swarm.run.join("results/forged").exists());
    assert!(!swarm.run.join("agents/2/work/forged").exists());
    assert_eq!(read(&swarm.run.join("agents/1/tmp/scratch")), "scratch\n");
    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
    wait_for("the end of the detached process", || {
        receiver.try_recv() == Ok(true)
    });
    assert_eq!(
        read(&swarm.run.join("agents/2/task.md")),
        format!(
            "Find the smallest number.\n\n## Facts\n\n\
             - The problem package is in /package.\n\
             - Commands start in {}. Keep your files there or in /tmp.\n\
             - `submit <file>...` sends files to the judge as one submission, prints its number and returns at once (if you already have an unstarted queued submission, it is automatically retracted and replaced); the verdict arrives in your inbox and is listed by `results`.\n\
             - `retract <n>` retracts one of your own unstarted queued submissions from this leg before judging begins; `submit --replaces <n> <file>...` queues a new submission and retracts `<n>` if still unstarted.\n\
             - `results` lists your settled submissions from this leg, newest first.\n\
             {}\
             - A reply without a tool call does not end your work: a message then tells you to continue.\n\
             - A job you leave running in the background is stopped when you reply without a tool call.\n\
             - Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it.\n\
             - The current record metadata (record.json) and winning files are read-only in {}.\n\
             - The machine has {} CPUs.\n",
            swarm.run.join("agents/2/work").display(),
            END_FACT,
            swarm.run.join("record").display(),
            cpus()
        )
    );
}

#[test]
fn under_bwrap_sharing_none_mounts_only_the_agents_own_results() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer; n=$(submit answer); await judged "$n"
touch "$session/judged"
idle"#,
        r#"
echo 4 > answer; n=$(submit answer); await judged "$n"
ls "$SMENOS_RUN" > seen
results > listing
touch done
idle"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with("isolated", json!(true));
    let child = swarm.spawn();
    wait_for("both agents", || {
        swarm.run.join("agents/1/judged").exists() && swarm.work(2, "done").exists()
    });
    assert_eq!(read(&swarm.work(2, "seen")), "agents\nbin\nsubmit\n");
    let listing = read(&swarm.work(2, "listing"));
    assert_eq!(
        listing,
        "number\tverdict\tmeasure\trecord\tnotes\n1\tvalid\t4\trecord\t\"ok\"\n"
    );
    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
}

#[test]
fn standard_output_is_appended_to_the_trace_and_standard_error_to_the_output() {
    let swarm = Swarm::new(&[
        r#"
echo start >> starts
start=$(wc -l < starts)
echo "{\"start\":$start}"
echo "said $start" >&2
[ "$start" -eq 1 ] && exit 0
exit 1"#,
        r#"
head -c 1000000 /dev/zero | tr '\0' a
echo
echo second >&2
exit 1"#,
    ])
    .with("restarts_max", json!(1));
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.run.join("traces/1.jsonl")),
        "{\"start\":1}\n{\"start\":2}\n{\"start\":3}\n"
    );
    assert_eq!(
        read(&swarm.run.join("agents/1/output")),
        "said 1\nsaid 2\nsaid 3\n"
    );
    let line = format!("{}\n", "a".repeat(1_000_000));
    assert_eq!(read(&swarm.run.join("traces/2.jsonl")), line.repeat(2));
    assert_eq!(read(&swarm.run.join("agents/2/output")), "second\nsecond\n");
    let lines: Vec<Value> = swarm
        .events_named("agent_exit")
        .iter()
        .filter(|event| event["agent"] == 1)
        .map(|event| event["output_last_line"].clone())
        .collect();
    assert_eq!(lines, [Value::Null, json!("said 2"), json!("said 3")]);
}

#[test]
fn a_trace_left_without_a_line_end_gets_one_before_the_next_start() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
[ "$(wc -l < starts)" -eq 1 ] && { printf '{"half'; exit 0; }
echo '{"whole":true}'
exit 1"#]);
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.run.join("traces/1.jsonl")),
        "{\"half\n{\"whole\":true}\n"
    );
}

#[test]
fn under_bwrap_a_command_finds_no_trace_by_path() {
    let swarm = Swarm::new(&[r#"
echo '{"traced":true}'
ls "$SMENOS_RUN" > listing
ls "$SMENOS_RUN/traces" > traces 2>&1
cat "$SMENOS_RUN/traces/1.jsonl" > trace 2>&1
(echo forged >> "$SMENOS_RUN/traces/1.jsonl") 2>/dev/null && touch forged
exit 1"#])
    .with("sandbox", json!("bwrap"));
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.run.join("traces/1.jsonl")),
        "{\"traced\":true}\n"
    );
    let listing = read(&swarm.work(1, "listing"));
    assert!(!listing.contains("traces"), "{listing}");
    assert!(listing.contains("agents"), "{listing}");
    for name in ["traces", "trace"] {
        let found = read(&swarm.work(1, name));
        assert!(found.ends_with("No such file or directory\n"), "{found}");
    }
    assert!(!swarm.work(1, "forged").exists());
}

const MODEL_CALL: &str = r#"echo '{"event":"model","input_tokens":400000,"cached_input_tokens":200000,"output_tokens":100000}' >> "$session/journal.jsonl""#;

#[test]
fn a_continued_run_keeps_its_results_its_record_and_its_sessions() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1) echo 5 > answer; submit answer > /dev/null; await judged 1; exit 1;;
2) cat "$session"/inbox/*-continues.md > continued
   cp "$session/config.json" "$session/prompt.md" .
   results > listing
   for answer in 7 3; do echo "$answer" > answer; n=$(submit answer); echo "$n" >> submitted; await judged "$n"; done
   exit 1;;
esac"#])
    .starting_record("9\n");
    swarm.ended("agents_ended");
    let kept = |swarm: &Swarm| {
        [
            read(&swarm.run.join("results/package/0.json")),
            read(&swarm.run.join("results/1/1.json")),
            read(&swarm.run.join("agents/1/task.md")),
        ]
    };
    let before = kept(&swarm);
    std::fs::write(swarm.root.join("prompt.md"), "You are a changed agent.\n")
        .expect("change the prompt");
    let swarm = swarm.with("model", json!("model-two"));
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.names(),
        [
            "start",
            "result",
            "record",
            "agent_start",
            "submission",
            "result",
            "record",
            "agent_exit",
            "end",
            "start",
            "agent_start",
            "submission",
            "result",
            "submission",
            "result",
            "record",
            "agent_exit",
            "end"
        ]
    );
    for start in swarm.events_named("start") {
        assert_eq!(start["agents"], 1);
        assert_eq!(start["isolated"], false);
        assert!(start.get("sharing").is_none());
        assert_eq!(start["sandbox"], "none");
        assert!(start.get("roles").is_none());
    }
    assert_eq!(before, kept(&swarm));
    assert_eq!(read(&swarm.work(1, "continued")), "The run continues.\n");
    let config: Value =
        serde_json::from_str(&read(&swarm.work(1, "config.json"))).expect("a configuration");
    assert_eq!(config["model"], "model-two");
    assert_eq!(
        read(&swarm.work(1, "prompt.md")),
        "You are a changed agent.\n"
    );
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         1\tvalid\t5\trecord\t\"ok\"\n"
    );
    assert_eq!(read(&swarm.work(1, "submitted")), "2\n3\n");
    let records: Vec<u64> = swarm
        .events_named("record")
        .iter()
        .map(|event| event["number"].as_u64().expect("a number"))
        .collect();
    assert_eq!(records, [0, 1, 3]);
    assert_eq!(read(&swarm.run.join("record/answer")), "3\n");
    assert_eq!(swarm.agent_starts(), [json!([1, 1]), json!([1, 2])]);
    let status = swarm.status();
    assert!(status.starts_with("run\tended: agents_ended\n"), "{status}");
    assert!(status.contains("\nsubmissions\t3\n"), "{status}");
    assert!(
        status.ends_with("1\t-\tended: exit 1 after 0 restarts\t2\t$0.00\t3\t3\t3\t-\tnone\n"),
        "{status}"
    );
}

#[test]
fn a_continued_run_refreshes_task_md_for_kept_sessions() {
    let swarm = Swarm::new(&["touch kept; exit 1", "exit 1"]).with("agents", json!(1));
    let brief_one = swarm.brief("one.md", b"Try primes first.\n");
    let swarm = swarm.with(
        "roles",
        json!([{ "name": "scout", "count": 1, "brief": brief_one }]),
    );
    swarm.ended("agents_ended");
    let first = read(&swarm.run.join("agents/1/task.md"));
    assert!(first.starts_with(PROBLEM), "{first}");
    assert!(!first.contains("You are agent"), "{first}");
    assert!(
        first.contains(
            "\n- A reply without a tool call does not end your work: a message then tells you to continue.\n"
        ),
        "{first}"
    );
    assert!(
        !first.contains("A message arrives in your inbox when"),
        "{first}"
    );
    assert!(
        first.ends_with("\n\n## Brief\n\nTry primes first.\n"),
        "{first}"
    );

    std::fs::write(
        swarm.package.join("problem.md"),
        "Find the largest number.\n",
    )
    .expect("change the problem");
    let brief_one_next = swarm.brief("one-next.md", b"Try even numbers.\n");
    let brief_two = swarm.brief("two.md", b"Try odd numbers.\n");
    let swarm = swarm
        .with("agents", json!(2))
        .with("continue_minutes_min", json!(0.5))
        .with("end_warning_minutes", json!(0.25))
        .with(
            "roles",
            json!([
                { "name": "scout", "count": 1, "brief": brief_one_next },
                { "name": "builder", "count": 1, "brief": brief_two },
            ]),
        );
    swarm.continued("agents_ended");
    assert!(swarm.work(1, "kept").exists());
    let second = read(&swarm.run.join("agents/1/task.md"));
    assert!(second.starts_with("Find the largest number.\n"), "{second}");
    assert!(!second.contains(PROBLEM), "{second}");
    assert!(!second.contains("You are agent"), "{second}");
    assert!(
        second.contains("\n- A message arrives in your inbox when 0.25 min of the run are left.\n"),
        "{second}"
    );
    assert!(
        second.contains(
            "\n- A reply without a tool call does not end your work: a message then tells you to continue, until the last 0.5 min of the run.\n"
        ),
        "{second}"
    );
    assert!(
        second.ends_with("\n\n## Brief\n\nTry even numbers.\n"),
        "{second}"
    );
    assert!(!second.contains("Try primes first."), "{second}");
    assert!(!second.contains("Try odd numbers."), "{second}");
    let agent_two = read(&swarm.run.join("agents/2/task.md"));
    assert!(
        agent_two.starts_with("Find the largest number.\n"),
        "{agent_two}"
    );
    assert!(!agent_two.contains("You are agent"), "{agent_two}");
    assert!(
        agent_two.ends_with("\n\n## Brief\n\nTry odd numbers.\n"),
        "{agent_two}"
    );

    let swarm = swarm
        .with("end_warning_minutes", json!(0))
        .with("continue_minutes_min", json!(2.0));
    swarm.continued("agents_ended");
    let third = read(&swarm.run.join("agents/1/task.md"));
    assert!(third.starts_with("Find the largest number.\n"), "{third}");
    assert!(!third.contains("You are agent"), "{third}");
    assert!(
        !third.contains("A message arrives in your inbox when"),
        "{third}"
    );
    assert!(
        third.contains(
            "\n- A reply without a tool call ends your work: no message tells you to continue.\n"
        ),
        "{third}"
    );
    assert!(
        third.ends_with("\n\n## Brief\n\nTry even numbers.\n"),
        "{third}"
    );
}

#[test]
fn a_continued_run_notifies_kept_sessions_when_task_md_changes() {
    let script = r#"
echo start >> starts
n=$(wc -l < starts)
if ls "$session"/inbox/*-continues.md >/dev/null 2>&1; then
  cat "$session"/inbox/*-continues.md > "continues-$n"
  rm "$session"/inbox/*-continues.md
fi
exit 1"#;
    let unchanged = "The run continues.\n";
    let changed = "The run continues. Your task instructions in $SMENOS_SESSION/task.md changed; read $SMENOS_SESSION/task.md before your next step.\n";

    let swarm = Swarm::new(&[script, script, script]).with("agents", json!(2));
    let principle = swarm.brief("principle.md", b"Think carefully.\n");
    let brief_one = swarm.brief("one.md", b"Try primes.\n");
    let brief_two = swarm.brief("two.md", b"Try squares.\n");
    let swarm = swarm.with("operating_principle", json!(&principle)).with(
        "roles",
        json!([
            { "name": "scout", "count": 1, "brief": &brief_one },
            { "name": "builder", "count": 1, "brief": &brief_two },
        ]),
    );
    swarm.ended("agents_ended");
    assert!(!swarm.work(1, "continues-1").exists());
    assert!(!swarm.work(2, "continues-1").exists());

    let swarm = swarm.with("model", json!("model-two"));
    swarm.continued("agents_ended");
    assert_eq!(read(&swarm.work(1, "continues-2")), unchanged);
    assert_eq!(read(&swarm.work(2, "continues-2")), unchanged);

    std::fs::write(&principle, "   \n").expect("blank the operating principle");
    let error = swarm.refuses("continue", &[]);
    assert!(
        error.contains(&format!(
            "{} is blank; write the operating principle in it",
            principle.display()
        )),
        "{error}"
    );

    std::fs::write(&principle, "Verify everything twice.\n").expect("update operating principle");
    swarm.continued("agents_ended");
    for agent in [1, 2] {
        assert_eq!(read(&swarm.work(agent, "continues-3")), changed);
        let task = read(&swarm.run.join(format!("agents/{agent}/task.md")));
        assert!(
            task.contains("\n\n## Operating principle\n\nVerify everything twice.\n\n## Brief\n\n"),
            "{task}"
        );
    }

    std::fs::write(&brief_one, "Try even numbers.\n").expect("update brief one");
    swarm.continued("agents_ended");
    assert_eq!(read(&swarm.work(1, "continues-4")), changed);
    assert_eq!(read(&swarm.work(2, "continues-4")), unchanged);
    let task_one = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task_one.ends_with("\n\n## Brief\n\nTry even numbers.\n"),
        "{task_one}"
    );

    std::fs::write(
        swarm.package.join("problem.md"),
        "Find the largest number.\n",
    )
    .expect("update problem");
    swarm.continued("agents_ended");
    for agent in [1, 2] {
        assert_eq!(read(&swarm.work(agent, "continues-5")), changed);
        let task = read(&swarm.run.join(format!("agents/{agent}/task.md")));
        assert!(task.starts_with("Find the largest number.\n"), "{task}");
    }

    let mut swarm = swarm;
    swarm
        .config
        .as_object_mut()
        .expect("a config object")
        .remove("operating_principle");
    swarm.continued("agents_ended");
    for agent in [1, 2] {
        assert_eq!(read(&swarm.work(agent, "continues-6")), changed);
        let task = read(&swarm.run.join(format!("agents/{agent}/task.md")));
        assert!(!task.contains("## Operating principle"), "{task}");
    }

    let brief_three = swarm.brief("three.md", b"Try cubes.\n");
    let swarm = swarm.with("agents", json!(3)).with(
        "roles",
        json!([
            { "name": "scout", "count": 1, "brief": &brief_one },
            { "name": "builder", "count": 1, "brief": &brief_two },
            { "name": "verifier", "count": 1, "brief": &brief_three },
        ]),
    );
    swarm.continued("agents_ended");
    assert_eq!(read(&swarm.work(1, "continues-7")), unchanged);
    assert_eq!(read(&swarm.work(2, "continues-7")), unchanged);
    assert!(!swarm.work(3, "continues-1").exists());
}

#[test]
fn a_continued_run_protects_kept_sessions_against_role_changes_until_replaced() {
    let swarm = Swarm::new(&["exit 1", "exit 1", "exit 1"]).with("agents", json!(2));
    let scout_brief = swarm.brief("scout.md", b"Explore widely.\n");
    let builder_brief = swarm.brief("builder.md", b"Build carefully.\n");
    let critic_brief = swarm.brief("critic.md", b"Find flaws.\n");
    let swarm = swarm.with(
        "roles",
        json!([
            { "name": "scout", "count": 1, "brief": &scout_brief },
            { "name": "builder", "count": 1, "brief": &builder_brief },
        ]),
    );
    swarm.ended("agents_ended");
    assert_eq!(
        swarm.events_named("start")[0]["roles"],
        json!(["scout", "builder"])
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\tscout\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             2\tbuilder\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    let events_before = swarm.events().len();
    let shifted = swarm.with("agents", json!(3)).with(
        "roles",
        json!([
            { "name": "scout", "count": 2, "brief": &scout_brief },
            { "name": "builder", "count": 1, "brief": &builder_brief },
        ]),
    );
    let error = shifted.refuses("continue", &[]);
    assert!(
        error.contains(&format!(
            "agent 2 ran as role \"builder\" and is now \"scout\"; append new agents at the end of roles, or run `smenos replace {} 2` first",
            shifted.run.display()
        )),
        "{error}"
    );
    assert_eq!(shifted.events().len(), events_before);
    assert!(!shifted.run.join("agents/3").exists());

    let mut swarm = shifted.with(
        "roles",
        json!([
            { "name": "scout", "count": 1, "brief": &scout_brief },
            { "name": "builder", "count": 1, "brief": &builder_brief },
            { "name": "scout", "count": 1, "brief": &scout_brief },
        ]),
    );
    swarm.config_write();
    let pre_continue_status = swarm.status();
    assert!(
        pre_continue_status.ends_with(
            "1\tscout\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             2\tbuilder\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             3\t-\tstopped\t0\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{pre_continue_status}"
    );
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.events_named("start")[1]["roles"],
        json!(["scout", "builder", "scout"])
    );
    let agent_three_task = read(&swarm.run.join("agents/3/task.md"));
    assert!(
        !agent_three_task.contains("You are agent"),
        "{agent_three_task}"
    );
    assert!(
        agent_three_task.ends_with("\n\n## Brief\n\nExplore widely.\n"),
        "{agent_three_task}"
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\tscout\tended: exit 1 after 0 restarts\t2\t$0.00\t0\t0\t-\t-\tnone\n\
             2\tbuilder\tended: exit 1 after 0 restarts\t2\t$0.00\t0\t0\t-\t-\tnone\n\
             3\tscout\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    let saved_roles = swarm.config["roles"].clone();
    swarm
        .config
        .as_object_mut()
        .expect("a config object")
        .remove("roles");
    let error = swarm.refuses("continue", &[]);
    assert!(
        error.contains(&format!(
            "agent 1 ran as role \"scout\" and now has no role; keep its role in roles, or run `smenos replace {} 1` first",
            swarm.run.display()
        )),
        "{error}"
    );
    swarm.config["roles"] = saved_roles;

    swarm.replace(2);
    let mut swarm = swarm.with(
        "roles",
        json!([
            { "name": "scout", "count": 1, "brief": &scout_brief },
            { "name": "critic", "count": 1, "brief": &critic_brief },
            { "name": "scout", "count": 1, "brief": &scout_brief },
        ]),
    );
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.events_named("start")[2]["roles"],
        json!(["scout", "critic", "scout"])
    );
    let agent_two_task = read(&swarm.run.join("agents/2/task.md"));
    assert!(
        !agent_two_task.contains("You are agent"),
        "{agent_two_task}"
    );
    assert!(
        agent_two_task.ends_with("\n\n## Brief\n\nFind flaws.\n"),
        "{agent_two_task}"
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\tscout\tended: exit 1 after 0 restarts\t3\t$0.00\t0\t0\t-\t-\tnone\n\
             2\tcritic\tended: exit 1 after 0 restarts\t3\t$0.00\t0\t0\t-\t-\tnone\n\
             3\tscout\tended: exit 1 after 0 restarts\t2\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    for agent in [1, 2, 3] {
        swarm.replace(agent);
    }
    swarm
        .config
        .as_object_mut()
        .expect("a config object")
        .remove("roles");
    swarm.continued("agents_ended");
    assert!(swarm.events_named("start")[3].get("roles").is_none());
    let agent_one_task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        !agent_one_task.contains("You are agent"),
        "{agent_one_task}"
    );
    assert!(!agent_one_task.contains("## Brief"), "{agent_one_task}");
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\t-\tended: exit 1 after 0 restarts\t4\t$0.00\t0\t0\t-\t-\tnone\n\
             2\t-\tended: exit 1 after 0 restarts\t4\t$0.00\t0\t0\t-\t-\tnone\n\
             3\t-\tended: exit 1 after 0 restarts\t3\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    let no_roles = Swarm::new(&["exit 1", "exit 1"]);
    let scout = no_roles.brief("scout.md", b"Explore.\n");
    let builder = no_roles.brief("builder.md", b"Build.\n");
    no_roles.ended("agents_ended");
    assert!(no_roles.events_named("start")[0].get("roles").is_none());

    let no_roles = no_roles.with(
        "roles",
        json!([
            { "name": "scout", "count": 1, "brief": &scout },
            { "name": "builder", "count": 1, "brief": &builder },
        ]),
    );
    let error = no_roles.refuses("continue", &[]);
    assert!(
        error.contains(&format!(
            "agent 1 ran without a role and is now \"scout\"; omit roles, or run `smenos replace {} 1` first",
            no_roles.run.display()
        )),
        "{error}"
    );
    no_roles.replace(1);
    let error = no_roles.refuses("continue", &[]);
    assert!(
        error.contains(&format!(
            "agent 2 ran without a role and is now \"builder\"; omit roles, or run `smenos replace {} 2` first",
            no_roles.run.display()
        )),
        "{error}"
    );
    no_roles.replace(2);
    no_roles.continued("agents_ended");
    assert_eq!(
        no_roles.events_named("start")[1]["roles"],
        json!(["scout", "builder"])
    );
    let status = no_roles.status();
    assert!(
        status.ends_with(
            "1\tscout\tended: exit 1 after 0 restarts\t2\t$0.00\t0\t0\t-\t-\tnone\n\
             2\tbuilder\tended: exit 1 after 0 restarts\t2\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    let journal_path = no_roles.run.join("journal.jsonl");
    let broken =
        read(&journal_path).replace(r#""roles":["scout","builder"]"#, r#""roles":["scout"]"#);
    std::fs::write(&journal_path, broken).expect("rewrite journal");
    let error = no_roles.refuses("continue", &[]);
    assert!(
        error.contains("has 1 roles for 2 agents; fix that event to list one role per agent"),
        "{error}"
    );
}

#[test]
fn a_run_that_never_ran_or_still_runs_is_not_continued_and_status_shows_the_current_part() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
[ "$(wc -l < starts)" -eq 1 ] && exit 1
touch second
idle"#]);
    for (name, arguments) in [("continue", &[][..]), ("replace", &["1"][..])] {
        let error = swarm.refuses(name, arguments);
        assert!(
            error.contains("never ran; start it with `smenos run`"),
            "{error}"
        );
    }
    assert!(!swarm.run.join("journal.jsonl").exists());
    swarm.ended("agents_ended");
    let child = swarm.start("continue");
    wait_for("the second start", || swarm.work(1, "second").exists());
    let status = swarm.status();
    assert!(status.starts_with("run\trunning\n"), "{status}");
    assert!(
        status.ends_with("1\t-\trunning\t2\t$0.00\t0\t0\t-\t0m\t-\n"),
        "{status}"
    );
    for (name, arguments, refusal) in [
        ("continue", &[][..], "a supervisor is already running"),
        ("run", &[][..], "a supervisor is already running"),
    ] {
        let error = swarm.refuses(name, arguments);
        assert!(error.contains(refusal), "{error}");
    }
    assert!(swarm.run.join("agents/1").exists());
    signal(&child, "TERM");
    finished(child);
    wait_for("the end of the part", || {
        swarm.events_named("end").len() == 2
    });
    assert_eq!(swarm.last_end()["reason"], "interrupted");
    let status = swarm.status();
    assert!(status.starts_with("run\tended: interrupted\n"), "{status}");
    assert!(
        status.ends_with("1\t-\tstopped\t2\t$0.00\t0\t0\t-\t-\t-\n"),
        "{status}"
    );
}

#[test]
fn a_run_whose_supervisor_was_killed_is_continued_and_its_numbered_submission_judged() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo gate > answer
  echo $$ > $ROOT/pid
  submit answer > number
  exec sleep 100000
fi
await judged 1
exit 1"#]);
    swarm.config_write();
    let mut supervisor = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
        .args(["supervise", "run"])
        .arg(&swarm.run)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("start the supervisor");
    wait_for("the submission's number", || {
        swarm.work(1, "number").exists() && read(&swarm.work(1, "number")) == "1\n"
    });
    wait_for("the judge", || swarm.run.join("judge/1/work").exists());
    signal(&supervisor, "KILL");
    exited(&mut supervisor);
    let killed = Command::new("kill")
        .args(["-s", "KILL", read(&swarm.root.join("pid")).trim()])
        .status()
        .expect("run kill");
    assert!(killed.success());
    assert!(swarm.events_named("end").is_empty());
    let crashed = swarm.status();
    assert!(crashed.starts_with("run\tcrashed\n"), "{crashed}");
    assert!(
        crashed.ends_with("1\t-\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{crashed}"
    );
    assert!(swarm.run.join("judge/1").exists());
    std::fs::write(swarm.package.join("open"), "").expect("open the gate");
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.names(),
        [
            "start",
            "agent_start",
            "submission",
            "end",
            "start",
            "agent_start",
            "result",
            "record",
            "agent_exit",
            "end"
        ]
    );
    assert_eq!(swarm.events_named("end")[0]["reason"], "interrupted");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 1.0));
    assert_eq!(read(&swarm.run.join("record/answer")), "gate\n");
    assert_eq!(swarm.agent_starts(), [json!([1, 1]), json!([1, 2])]);
}

#[test]
fn a_continued_run_may_have_more_agents_but_not_fewer_nor_another_sharing_or_sandbox() {
    let mut swarm = Swarm::new(&["exit 1", "exit 1", "exit 1"])
        .with("agents", json!(2))
        .with("isolated", json!(false));
    swarm.ended("agents_ended");
    let events = swarm.events().len();
    for (key, value, refusal) in [
        (
            "agents",
            json!(1),
            "agents is 1 but the run had 2; the results and the spend of every agent stay in the run, so agents may grow, never shrink: set it to 2 or more",
        ),
        (
            "isolated",
            json!(true),
            "isolated is true but the run started with false",
        ),
        (
            "sandbox",
            json!("bwrap"),
            "sandbox is \"bwrap\" but the run started with \"none\"",
        ),
    ] {
        let before = swarm.config[key].clone();
        swarm.config[key] = value;
        let error = swarm.refuses("continue", &[]);
        assert!(error.contains(refusal), "{error}");
        swarm.config[key] = before;
    }
    assert_eq!(swarm.events().len(), events);
    let swarm = swarm.with("agents", json!(3));
    swarm.continued("agents_ended");
    assert_eq!(swarm.events_named("start")[1]["agents"], 3);
    let task = read(&swarm.run.join("agents/3/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    assert!(!task.contains("You are agent"), "{task}");
    assert!(
        task.contains(
            "\n- A reply without a tool call does not end your work: a message then tells you to continue.\n"
        ),
        "{task}"
    );
    let first = read(&swarm.run.join("agents/1/task.md"));
    assert!(first.contains(END_FACT), "{first}");
    assert!(!first.contains("You are agent"), "{first}");
    for agent in [1, 2] {
        let names = inbox_names(&swarm, agent);
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].ends_with("-continues.md"), "{names:?}");
    }
    assert_eq!(inbox_names(&swarm, 3), Vec::<String>::new());
    assert_eq!(
        swarm.agent_starts(),
        [
            json!([1, 1]),
            json!([1, 2]),
            json!([2, 1]),
            json!([2, 2]),
            json!([3, 1])
        ]
    );
    assert!(
        swarm
            .status()
            .ends_with("3\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n")
    );
}

#[test]
fn the_budget_is_for_every_part_and_a_replaced_session_still_counts() {
    let script = format!(
        r#"
echo start >> starts
{MODEL_CALL}
[ "$(wc -l < starts)" -eq 2 ] && idle
echo 5 > answer; submit answer > /dev/null
exit 1"#
    );
    let swarm = Swarm::new(&[&script]).with("budget_dollars", json!(1.0));
    swarm.ended("agents_ended");
    assert_eq!(swarm.end()["spend_dollars"], 0.5);
    swarm.continued("budget");
    assert_eq!(swarm.last_end()["spend_dollars"], 1.0);
    let refusal = "the run has spent $1.00 and budget_dollars is 1; raise budget_dollars in";
    let error = swarm.refuses("continue", &[]);
    assert!(error.contains(refusal), "{error}");
    let events = swarm.events().len();
    let replaced = swarm.replace(1);
    assert_eq!(
        replaced,
        format!(
            "smenos: removed the session of agent 1 ({}); the agent starts fresh at the next `smenos continue`\n",
            swarm.run.join("agents/1").display()
        )
    );
    assert!(!swarm.run.join("agents/1").exists());
    assert!(!swarm.run.join("replaced").exists());
    let event = swarm.events().pop().expect("an event");
    assert_eq!(swarm.events().len(), events + 1);
    assert_eq!(event["event"], "agent_replaced");
    assert_eq!(event["agent"], 1);
    assert_eq!(event["dollars"], 1.0);
    assert!(event.get("session").is_none(), "{event}");
    for (agent, refusal) in [
        ("1", "agent 1 has no session in"),
        ("7", "agent 7 has no session in"),
        ("one", "\"one\" is not an agent's number"),
    ] {
        let error = swarm.refuses("replace", &[agent]);
        assert!(error.contains(refusal), "{error}");
    }
    let error = swarm.refuses("continue", &[]);
    assert!(error.contains(refusal), "{error}");
    let status = swarm.status();
    assert!(status.starts_with("run\tended: budget\n"), "{status}");
    assert!(status.contains("\nspend\t$1.00 / $1.00\n"), "{status}");
    assert!(
        status.ends_with("1\t-\tstopped\t2\t$1.00\t1\t1\t5\t-\t-\n"),
        "{status}"
    );
    let swarm = swarm.with("budget_dollars", json!(2.0));
    swarm.continued("agents_ended");
    assert_eq!(swarm.last_end()["spend_dollars"], 1.5);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    let replaced_inbox = inbox_names(&swarm, 1);
    assert_eq!(replaced_inbox.len(), 1, "{replaced_inbox:?}");
    assert!(
        replaced_inbox[0].ends_with("-result-1.md"),
        "{replaced_inbox:?}"
    );
    assert_eq!(
        swarm.agent_starts(),
        [json!([1, 1]), json!([1, 2]), json!([1, 3])]
    );
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(
        swarm.result("1", 2),
        valid_leg(2, json!(1), json!(2), json!(1), 5.0)
    );
    let status = swarm.status();
    assert!(status.contains("\nspend\t$1.50 / $2.00\n"), "{status}");
    assert!(
        status.ends_with("1\t-\tended: exit 1 after 0 restarts\t3\t$1.50\t2\t2\t5\t-\tnone\n"),
        "{status}"
    );
    swarm.replace(1);
    assert!(!swarm.run.join("agents/1").exists());
    assert!(!swarm.run.join("replaced").exists());
    assert!(swarm.run.join("traces/1.jsonl").exists());
}

#[test]
fn every_part_has_its_own_restarts_and_starts_a_finished_agent_again() {
    let swarm = Swarm::new(&["exit 5", "exit 0"])
        .with("restarts_max", json!(1))
        .with("continue_minutes_min", json!(1.5));
    swarm.ended("agents_finished");
    swarm.continued("agents_finished");
    let mut ended = exits(&swarm);
    ended.sort_by_key(|exit| exit[0].as_u64());
    assert_eq!(
        ended,
        [
            json!([1, 5, "restart"]),
            json!([1, 5, "ended"]),
            json!([1, 5, "restart"]),
            json!([1, 5, "ended"]),
            json!([2, 0, "finished"]),
            json!([2, 0, "finished"])
        ]
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\t-\tended: exit 5 after 1 restarts\t4\t$0.00\t0\t0\t-\t-\tnone\n\
             2\t-\tfinished\t2\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{status}"
    );
}

#[test]
fn under_bwrap_a_replaced_session_is_not_mounted() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
ls "$SMENOS_RUN" > seen
exit 1"#])
    .with("sandbox", json!("bwrap"))
    .with("isolated", json!(true));
    swarm.ended("agents_ended");
    swarm.replace(1);
    assert!(!swarm.run.join("agents/1").exists());
    assert!(!swarm.run.join("replaced").exists());
    swarm.continued("agents_ended");
    assert!(!swarm.run.join("replaced").exists());
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    assert!(!task.contains("You are agent"), "{task}");
    assert!(
        task.contains(
            "\n- A job you leave running in the background is stopped when you reply without a tool call.\n"
        ),
        "{task}"
    );
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    assert_eq!(read(&swarm.work(1, "seen")), "agents\nbin\nsubmit\n");
}

#[test]
fn a_continued_run_keeps_what_was_withdrawn_and_can_withdraw_more() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1) for answer in 5 3 'refute [1]'; do echo "$answer" > answer; n=$(submit answer); await judged "$n"; done;;
2) results > listing; echo 'withdraw 4 [2]' > answer; n=$(submit answer); await judged "$n";;
esac
exit 1"#]);
    swarm.ended("agents_ended");
    let first = read(&swarm.run.join("results/1/1.json"));
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.names()[13..],
        [
            "start",
            "agent_start",
            "submission",
            "result",
            "withdrawn",
            "record",
            "agent_exit",
            "end"
        ]
    );
    assert_eq!(read(&swarm.run.join("results/1/1.json")), first);
    assert_eq!(swarm.result("1", 1), withdrawn(1, json!(1), 5.0, 3));
    assert_eq!(swarm.result("1", 2), withdrawn(2, json!(1), 3.0, 4));
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         3\tinvalid (scientific)\t-\t-\t\"refuted\"\n\
         2\tvalid\t3\trecord\t\"ok\"\n\
         1\twithdrawn\t5\t-\t\"ok\"\n"
    );
    let numbers = |name: &str| -> Vec<u64> {
        swarm
            .events_named(name)
            .iter()
            .map(|event| event["number"].as_u64().expect("a number"))
            .collect()
    };
    assert_eq!(numbers("record"), [1, 2, 4]);
    assert_eq!(numbers("withdrawn"), [1, 2]);
    assert!(swarm.events_named("record_none").is_empty());
    assert_eq!(read(&swarm.run.join("record/answer")), "withdraw 4 [2]\n");

    let swarm = Swarm::new(&[
        r#"
echo start >> starts
case "$(wc -l < starts)" in
1) for answer in 5 'refute [1]'; do echo "$answer" > answer; n=$(submit answer); await judged "$n"; done;;
2) for answer in 7 'refute [3]'; do echo "$answer" > answer; n=$(submit answer); await judged "$n"; done;;
esac
exit 1"#,
        "idle",
    ]);
    let part = [
        "start",
        "agent_start",
        "agent_start",
        "submission",
        "result",
        "record",
        "submission",
        "result",
        "withdrawn",
        "record_none",
        "agent_exit",
    ];
    let child = swarm.spawn();
    wait_for("the first part's work", || {
        swarm.names().len() == part.len()
    });
    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
    assert_eq!(
        std::fs::read_dir(swarm.run.join("record"))
            .expect("read the record")
            .count(),
        0
    );
    let child = swarm.start("continue");
    wait_for("the second part's work", || {
        swarm.names().len() == 2 * part.len() + 1
    });
    signal(&child, "TERM");
    finished(child);
    wait_for("the end of the part", || {
        swarm.events_named("end").len() == 2
    });
    let mut names = part.to_vec();
    names.push("end");
    names.extend(part);
    names.push("end");
    assert_eq!(swarm.names(), names);
    assert_eq!(swarm.result("1", 1), withdrawn(1, json!(1), 5.0, 2));
    assert_eq!(swarm.result("1", 3), withdrawn(3, json!(1), 7.0, 4));
    for agent in [1, 2] {
        let names = inbox_names(&swarm, agent);
        let count = |kind: &str| names.iter().filter(|name| name.ends_with(kind)).count();
        assert_eq!(count("-record.md"), 0, "{names:?}");
        assert_eq!(count("-continues.md"), 1, "{names:?}");
    }
}

#[test]
fn judgments_run_concurrently_up_to_judge_concurrency() {
    let swarm = Swarm::new(&[
        "echo 'hold a 5' > answer; submit answer > sub1; idle",
        "await test -e \"$PACKAGE/started-a\"; echo 'hold b 5' > answer; submit answer > sub2; idle",
        r#"
await test -e "$PACKAGE/started-b"
echo 'hold c 5' > answer
submit answer > sub3 &
await grep -qx 1 sub3
echo 'hold d 5' > answer
submit answer > sub4 &
await grep -qx 2 sub4
idle"#,
    ])
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(2));
    let mut child = swarm.spawn();
    wait_for("two concurrent judgments", || {
        swarm.package.join("started-a").exists() && swarm.package.join("started-b").exists()
    });
    wait_for("four accepted submissions", || {
        swarm.events_named("submission").len() == 4
    });
    assert!(swarm.run.join("judge/1").exists());
    assert!(swarm.run.join("judge/2").exists());
    assert!(!swarm.run.join("judge/3").exists());
    assert!(!swarm.package.join("started-c").exists());
    assert!(!swarm.run.join("judge/4").exists());
    assert!(!swarm.package.join("started-d").exists());
    std::fs::write(swarm.package.join("open-a"), "").expect("open gate a");
    wait_for("submission 3 to take the freed slot", || {
        swarm.run.join("results/1/1.json").exists() && swarm.package.join("started-c").exists()
    });
    assert!(swarm.run.join("judge/2").exists());
    assert!(swarm.run.join("judge/3").exists());
    assert!(!swarm.run.join("judge/4").exists());
    signal(&child, "TERM");
    assert!(exited(&mut child).signal().is_some());
    for gate in ["open-b", "open-c", "open-d"] {
        std::fs::write(swarm.package.join(gate), "").expect("open gate");
    }
    swarm.wait_end("interrupted");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(
        swarm.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 5.0)
    );
    assert_eq!(
        swarm.result("3", 3),
        valid_leg(3, json!(3), json!(1), json!(1), 5.0)
    );
    assert_eq!(
        swarm.result("3", 4),
        valid_leg(4, json!(3), json!(1), json!(2), 5.0)
    );

    let serial = Swarm::new(&[
        "echo 'hold a 5' > answer; submit answer > sub1; exit 1",
        r#"
await test -e "$PACKAGE/started-a"
echo 'hold b 5' > answer
submit answer > sub2 &
await grep -qx 1 sub2
echo 'hold c 5' > answer
submit answer > sub3 &
await grep -qx 2 sub3
wait
exit 1"#,
    ])
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(2));
    let child = serial.spawn();
    wait_for("three accepted submissions", || {
        serial.events_named("submission").len() == 3
    });
    assert!(serial.run.join("judge/1").exists());
    assert!(!serial.run.join("judge/2").exists());
    assert!(!serial.package.join("started-b").exists());
    std::fs::write(serial.package.join("open-a"), "").expect("open gate a");
    wait_for("submission 2 to start after submission 1 finishes", || {
        serial.run.join("results/1/1.json").exists() && serial.package.join("started-b").exists()
    });
    assert!(!serial.run.join("judge/3").exists());
    assert!(!serial.package.join("started-c").exists());
    std::fs::write(serial.package.join("open-b"), "").expect("open gate b");
    wait_for("submission 3 to start after submission 2 finishes", || {
        serial.run.join("results/2/2.json").exists() && serial.package.join("started-c").exists()
    });
    std::fs::write(serial.package.join("open-c"), "").expect("open gate c");
    finished(child);
    assert_eq!(serial.end()["reason"], "agents_ended");
    assert_eq!(serial.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(
        serial.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 5.0)
    );
    assert_eq!(
        serial.result("2", 3),
        valid_leg(3, json!(2), json!(1), json!(2), 5.0)
    );
}

#[test]
fn out_of_order_tied_judgments_give_the_record_to_the_lower_submission_number() {
    for direction in ["lower", "higher"] {
        let swarm = Swarm::new(&[
            r#"
echo 'hold a 5' > answer
submit answer > sub1
await test -e $ROOT/done
results > listing
exit 1"#,
            r#"
await test -e "$PACKAGE/started-a"
echo 5 > answer
submit answer > sub2
touch $ROOT/sub2-done
exit 1"#,
        ])
        .judge_direction(direction)
        .with("judge_concurrency", json!(2));
        let child = swarm.spawn();
        wait_for("submission 2 to finish first and hold the record", || {
            swarm.root.join("sub2-done").exists() && swarm.events_named("record").len() == 1
        });
        assert!(!swarm.run.join("results/1/1.json").exists());
        assert_eq!(swarm.events_named("record")[0]["number"], 2);
        assert_eq!(read(&swarm.run.join("record/answer")), "5\n");
        let mid_status = swarm.status();
        assert!(
            mid_status.contains("\nrecord\tresult 2, agent 2, measure 5\n"),
            "{mid_status}"
        );
        std::fs::write(swarm.package.join("open-a"), "").expect("open gate a");
        wait_for("submission 1 to finish and take the record on tie", || {
            swarm.run.join("results/1/1.json").exists() && swarm.events_named("record").len() == 2
        });
        std::fs::write(swarm.root.join("done"), "").expect("release agent 1");
        finished(child);
        assert_eq!(swarm.end()["reason"], "agents_ended");
        assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
        assert_eq!(
            swarm.result("2", 2),
            valid_leg(2, json!(2), json!(1), json!(1), 5.0)
        );
        let records: Vec<u64> = swarm
            .events_named("record")
            .iter()
            .map(|event| event["number"].as_u64().expect("a number"))
            .collect();
        assert_eq!(records, [2, 1]);
        assert_eq!(read(&swarm.run.join("record/answer")), "hold a 5\n");
        assert_eq!(read(&swarm.work(1, "sub1")), "1\n");
        assert_eq!(read(&swarm.work(2, "sub2")), "1\n");
        assert_eq!(
            read(&swarm.work(1, "listing")),
            "number\tverdict\tmeasure\trecord\tnotes\n\
             1\tvalid\t5\trecord\t\"ok\"\n"
        );
        let status = swarm.status();
        assert!(
            status.contains("\nrecord\tresult 1, agent 1, measure 5\n"),
            "{status}"
        );
    }
}

#[test]
fn a_judge_usage_limit_ends_the_run_leaves_the_submission_unjudged_and_continue_judges_it() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'limit 5' > answer
  submit answer > sub1
  idle
fi
await judged 1
exit 1"#]);
    let line = "judge limit reached: \"try later\"";
    std::fs::write(
        swarm.package.join("judge-limit"),
        format!("earlier stderr line\n  {line}  \n\n"),
    )
    .expect("set the judge limit");
    swarm.ended("judge_usage_limit");
    let end = swarm.end();
    assert_eq!(end["submission"], 1);
    assert_eq!(end["output_last_line"], line);
    assert!(!swarm.run.join("results/1/1.json").exists());
    assert!(swarm.run.join("results/1/1/answer").exists());
    assert!(!swarm.run.join("judge/1").exists());
    let status = swarm.status();
    assert!(
        status.starts_with(&format!("run\tended: judge_usage_limit\t{}\n", json!(line))),
        "{status}"
    );
    assert!(
        status.ends_with("1\t-\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{status}"
    );
    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear the judge limit");
    swarm.continued("agents_ended");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(read(&swarm.run.join("record/answer")), "limit 5\n");

    let silent = Swarm::new(&["echo 'limit 4' > answer; submit answer; idle"]);
    std::fs::write(silent.package.join("judge-limit"), "  \n\n").expect("set silent limit");
    silent.ended("judge_usage_limit");
    let end = silent.end();
    assert_eq!(end["submission"], 1);
    assert_eq!(end["output_last_line"], Value::Null);
    let status = silent.status();
    assert!(
        status.starts_with("run\tended: judge_usage_limit\tnone\n"),
        "{status}"
    );
}

#[test]
fn a_judge_usage_limit_on_the_starting_record_refuses_the_run() {
    let swarm = Swarm::new(&["exit 1"]).starting_record("limit 9\n");
    std::fs::write(
        swarm.package.join("judge-limit"),
        "judge limit on starting record\n",
    )
    .expect("set the judge limit");
    let error = swarm.refused();
    assert!(
        error.contains("usage limit") && error.contains("judge limit on starting record"),
        "{error}"
    );
    assert!(!swarm.run.join("journal.jsonl").exists());
    assert!(!swarm.run.join("judge/0").exists());

    std::fs::write(swarm.package.join("judge-limit"), "").expect("set empty judge limit");
    let error = swarm.refused();
    assert!(error.contains("usage limit"), "{error}");
    assert!(!swarm.run.join("journal.jsonl").exists());

    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear the judge limit");
    swarm.ended("agents_ended");
    assert_eq!(swarm.result("package", 0), valid(0, Value::Null, 9.0));
}

#[test]
fn a_judge_usage_limit_kills_concurrent_judgments_and_continue_judges_both() {
    let swarm = Swarm::new(&[
        r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'limit 5 started-b' > answer
  submit answer > sub1
  touch $ROOT/sub1-sent
  idle
fi
await judged 1
exit 1"#,
        r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  await test -e $ROOT/sub1-sent
  echo 'hold b 7' > answer
  submit answer > sub2
  idle
fi
await judged 1
exit 1"#,
    ])
    .with("judge_concurrency", json!(2));
    std::fs::write(swarm.package.join("judge-limit"), "judge limit reached\n")
        .expect("set the judge limit");
    swarm.ended("judge_usage_limit");
    let end = swarm.end();
    assert_eq!(end["submission"], 1);
    assert_eq!(end["output_last_line"], "judge limit reached");
    assert!(!swarm.run.join("judge/1").exists());
    assert!(!swarm.run.join("judge/2").exists());
    assert!(!swarm.run.join("results/1/1.json").exists());
    assert!(!swarm.run.join("results/2/2.json").exists());
    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear the judge limit");
    std::fs::write(swarm.package.join("open-b"), "").expect("open gate b");
    swarm.continued("agents_ended");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(
        swarm.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 7.0)
    );
    assert_eq!(
        read(&swarm.run.join("record/answer")),
        "limit 5 started-b\n"
    );
}

#[test]
fn a_judge_usage_limit_during_finish_drain_overrides_the_end_reason() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'limit 3 release-drain' > answer
  submit answer > sub1
  exit 1
fi
await judged 1
exit 1"#]);
    std::fs::write(swarm.package.join("judge-limit"), "limit during drain\n")
        .expect("set the judge limit");
    let child = swarm.spawn();
    wait_for("agent exit and judge start", || {
        !swarm.events_named("agent_exit").is_empty() && swarm.run.join("judge/1/work").exists()
    });
    std::fs::write(swarm.package.join("release-drain"), "").expect("release judge during drain");
    let output = finished(child);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: judge_usage_limit\n"
    );
    let end = swarm.end();
    assert_eq!(end["reason"], "judge_usage_limit");
    assert_eq!(end["submission"], 1);
    assert_eq!(end["output_last_line"], "limit during drain");
    assert!(!swarm.run.join("results/1/1.json").exists());
    assert!(!swarm.run.join("judge/1").exists());
    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear the judge limit");
    swarm.continued("agents_ended");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 3.0));
}

#[test]
fn agent_memory_bytes_kills_an_oversized_child_while_the_agent_and_supervisor_survive() {
    let limit = 64 * 1024 * 1024_u64;
    let swarm = Swarm::new(&[r#"
python3 -c 'b = bytearray(128 * 1024 * 1024); b[0::4096] = b"x" * 32768'
echo "$?" > alloc_exit
echo 5 > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .with("agent_memory_bytes", json!(limit));
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "alloc_exit")), "137\n");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.ends_with(&format!(
            "- The machine has {} CPUs.\n\
             - Each agent is limited to 64 MiB of memory ({limit} bytes); a process that exceeds it is killed.\n",
            cpus()
        )),
        "{task}"
    );
    let config = read(&swarm.run.join("agents/1/config.json"));
    assert!(!config.contains("agent_memory_bytes"), "{config}");
}

#[test]
fn under_bwrap_agent_memory_bytes_enforces_the_limit_without_leaking_host_env() {
    let limit = 64 * 1024 * 1024_u64;
    let swarm = Swarm::new(&[r#"
env > env_raw
python3 -c 'b = bytearray(128 * 1024 * 1024); b[0::4096] = b"x" * 32768'
echo "$?" > alloc_exit
echo 5 > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .with("sandbox", json!("bwrap"))
    .with("agent_memory_bytes", json!(limit));
    swarm.config_write();
    let output = finished(
        swarm
            .command("run")
            .env("HOST_SECRET", "do-not-leak")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start swarm"),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: agents_ended\n"
    );
    assert_eq!(read(&swarm.work(1, "alloc_exit")), "137\n");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    let env_raw = read(&swarm.work(1, "env_raw"));
    let allowed = [
        "HOME",
        "OLDPWD",
        "PACKAGE",
        "PATH",
        "PWD",
        "SHLVL",
        "SMENOS_AGENT",
        "SMENOS_RUN",
        "_",
    ];
    let mut seen = Vec::new();
    for line in env_raw.lines() {
        let Some((key, value)) = line.split_once('=') else {
            panic!("unexpected env line: {line}");
        };
        assert!(allowed.contains(&key), "leaked host env var: {line}");
        seen.push((key, value));
    }
    assert!(
        !env_raw.contains("XDG_RUNTIME_DIR")
            && !env_raw.contains("DBUS_SESSION_BUS_ADDRESS")
            && !env_raw.contains("HOST_SECRET"),
        "{env_raw}"
    );
    assert!(
        seen.contains(&("PACKAGE", "/package")),
        "missing PACKAGE in {env_raw}"
    );
    assert!(
        seen.contains(&("SMENOS_AGENT", "1")),
        "missing SMENOS_AGENT in {env_raw}"
    );
    let run_str = swarm.run.display().to_string();
    assert!(
        seen.contains(&("SMENOS_RUN", run_str.as_str())),
        "missing SMENOS_RUN in {env_raw}"
    );
    let home_str = swarm.run.join("agents/1/home").display().to_string();
    assert!(
        seen.contains(&("HOME", home_str.as_str())),
        "missing HOME in {env_raw}"
    );
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.ends_with(&format!(
            "- The machine has {} CPUs.\n\
             - Each agent is limited to 64 MiB of memory ({limit} bytes); a process that exceeds it is killed.\n",
            cpus()
        )),
        "{task}"
    );
}

#[test]
fn agent_memory_bytes_finds_the_user_bus_without_xdg_runtime_dir() {
    let limit = 64 * 1024 * 1024_u64;
    let swarm = Swarm::new(&[r#"
env > env_raw
python3 -c 'b = bytearray(128 * 1024 * 1024); b[0::4096] = b"x" * 32768'
echo "$?" > alloc_exit
exit 1"#])
    .with("sandbox", json!("bwrap"))
    .with("agent_memory_bytes", json!(limit));
    swarm.config_write();
    let output = finished(
        swarm
            .command("run")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start swarm"),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: agents_ended\n"
    );
    assert_eq!(read(&swarm.work(1, "alloc_exit")), "137\n");
    let env_raw = read(&swarm.work(1, "env_raw"));
    assert!(!env_raw.contains("XDG_RUNTIME_DIR"), "{env_raw}");
    assert!(!env_raw.contains("DBUS_SESSION_BUS_ADDRESS"), "{env_raw}");
}

#[test]
fn agent_memory_bytes_refuses_before_starting_when_user_systemd_is_unavailable() {
    let swarm = Swarm::new(&["exit 1"]).with("agent_memory_bytes", json!(64 * 1024 * 1024));
    swarm.config_write();
    let output = swarm
        .command("run")
        .env("XDG_RUNTIME_DIR", swarm.root.join("no-runtime-dir"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .stdin(Stdio::null())
        .output()
        .expect("run swarm");
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("systemd-run --user --scope"), "{error}");
    assert!(error.contains("omit agent_memory_bytes"), "{error}");
    assert!(!swarm.run.join("agents").exists());
    assert!(!swarm.run.join("journal.jsonl").exists());
}

fn valid_metrics_leg(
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
        "notes": notes,
    })
}

fn valid_metrics(number: u64, agent: Value, metrics: Value, notes: &str) -> Value {
    let (leg, leg_number) = if agent.is_null() {
        (Value::Null, Value::Null)
    } else {
        (json!(1), json!(number))
    };
    valid_metrics_leg(number, agent, leg, leg_number, metrics, notes)
}

fn withdrawn_metrics(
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
        "verdict": "withdrawn",
        "metrics": metrics,
        "notes": notes,
        "withdrawn_by": withdrawn_by,
    })
}

#[test]
fn judge_json_rejects_invalid_objective_configurations() {
    for (judge, expected) in [
        (
            json!({
                "command": FRONTIER_JUDGE,
                "direction": "lower",
                "metrics": { "gap": "lower" },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `direction`",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "missing field `objective`",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": {} },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "objective.metrics is empty; give at least one metric",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "empty name",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "-": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "\"-\" is reserved",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap extra": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "whitespace",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap\tx": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "whitespace",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap\nx": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "whitespace",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap\x1fx": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "control",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap=1": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "'='",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap,work": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "','",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap": "lower" } },
                "extra": true,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `extra`",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).judge_json(judge);
        let error = swarm.refused();
        assert!(error.contains(expected), "{error}");
        assert!(!swarm.run.join("journal.jsonl").exists());
    }
}

#[test]
fn judge_stdout_validation_rejects_mismatched_or_malformed_metrics_and_measure() {
    let swarm = Swarm::new(&[r#"
for line in \
    '{"valid":true,"measure":5,"notes":"ok"}' \
    '{"valid":true,"measure":5,"metrics":{"gap":1,"work":2},"notes":"ok"}' \
    '{"valid":true,"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1,"work":2,"extra":3},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1,"extra":3},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1e309,"work":2},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":NaN,"work":2},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1,"work":null},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1,"work":2},"notes":"good"}'
do
    printf '%s\n' "$line" > answer
    submit answer > /dev/null
done
await judged 10
exit 1"#])
    .judge_metrics(json!({ "gap": "lower", "work": "higher" }))
    .with("max_pending_per_agent", json!(10));
    swarm.ended("agents_ended");
    assert!(
        invalid_notes(&swarm.result("1", 1))
            .contains("this package uses metrics, not measure; omit measure and print metrics")
    );
    assert!(
        invalid_notes(&swarm.result("1", 2))
            .contains("this package uses metrics, not measure; omit measure and print metrics")
    );
    assert!(invalid_notes(&swarm.result("1", 3)).contains("without metrics"));
    let r4 = swarm.result("1", 4);
    let missing = invalid_notes(&r4);
    assert!(missing.contains("work"), "{missing}");
    let r5 = swarm.result("1", 5);
    let unknown = invalid_notes(&r5);
    assert!(unknown.contains("extra"), "{unknown}");
    let r6 = swarm.result("1", 6);
    let both = invalid_notes(&r6);
    assert!(both.contains("work") && both.contains("extra"), "{both}");
    for number in [7, 8, 9] {
        let result = swarm.result("1", number);
        assert_eq!(result["verdict"], "invalid", "{result}");
        assert!(result.get("metrics").is_none(), "{result}");
        assert!(result.get("measure").is_none(), "{result}");
    }
    assert_eq!(
        swarm.result("1", 10),
        valid_metrics(10, json!(1), json!({ "gap": 1.0, "work": 2.0 }), "good")
    );

    let single = Swarm::new(&[r#"
for line in \
    '{"valid":true,"metrics":{"gap":1},"notes":"ok"}' \
    '{"valid":true,"measure":5,"metrics":{"gap":1},"notes":"ok"}' \
    '{"valid":true,"measure":5,"notes":"ok"}'
do
    printf '%s\n' "$line" > answer
    submit answer > /dev/null
done
await judged 3
exit 1"#])
    .judge_json(json!({
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "single-direction",
            "direction": "lower",
        },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .with("max_pending_per_agent", json!(3));
    single.ended("agents_ended");
    assert!(
        invalid_notes(&single.result("1", 1)).contains("this package uses measure, not metrics")
    );
    assert!(
        invalid_notes(&single.result("1", 2)).contains("this package uses measure, not metrics")
    );
    assert_eq!(single.result("1", 3), valid(3, json!(1), 5.0));
}

#[test]
fn frontier_pareto_dominance_ties_results_status_journal_and_news() {
    let swarm = Swarm::new(&[
        r#"
printf '%s\n' '{"valid":true,"metrics":{"work":90,"gap":4,"ct_excess":0},"notes":"s1"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict1
touch $ROOT/s1-done
await test -e $ROOT/s4-done
cp "$SMENOS_RUN/frontier/frontier.json" frontier_after_s4.json
printf '%s\n' '{"valid":true,"metrics":{"work":85.25,"gap":8.5,"ct_excess":0},"notes":"s5"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict5
printf '%s\n' '{"valid":false,"notes":"broken"}' > answer
submit answer > /dev/null
await judged 3
printf '%s\n' '{"valid":true,"metrics":{"work":82,"gap":7,"ct_excess":0},"notes":"s7"}' > answer
submit answer > /dev/null
await judged 4
results > listing
touch $ROOT/one-done
exit 1"#,
        r#"
await test -e $ROOT/s1-done
cp "$SMENOS_RUN/frontier/frontier.json" frontier_after_s1.json
printf '%s\n' '{"valid":true,"metrics":{"work":95,"gap":4,"ct_excess":2},"notes":"s2"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict2
printf '%s\n' '{"valid":true,"metrics":{"work":90,"gap":4,"ct_excess":0},"notes":"s3"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict3
printf '%s\n' '{"valid":true,"metrics":{"work":80,"gap":6,"ct_excess":0},"notes":"s4"}' > answer
submit answer > /dev/null
v3() { ls "$session"/inbox/*-result-3.md; }
await v3
cat "$session"/inbox/*-result-3.md > verdict4
touch $ROOT/s4-done
await test -e $ROOT/one-done
cp "$SMENOS_RUN/frontier/frontier.json" frontier_final.json
exit 1"#,
    ])
    .judge_metrics(json!({
        "work": "lower",
        "gap": "higher",
        "ct_excess": "lower",
    }))
    .starting_record(r#"{"valid":true,"metrics":{"work":100,"gap":5,"ct_excess":1},"notes":"base"}"#);
    swarm.ended("agents_ended");
    assert!(!swarm.run.join("record").exists());
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.contains(&format!(
            "- The current non-dominated frontier metadata (frontier.json) and entry directories (<id>/) are read-only in {}.\n",
            swarm.run.join("frontier").display()
        )),
        "{task}"
    );
    assert!(!task.contains("shared"), "{task}");
    assert!(!task.contains("record.json"), "{task}");
    assert_eq!(
        swarm.result("package", 0),
        valid_metrics(
            0,
            Value::Null,
            json!({ "ct_excess": 1.0, "gap": 5.0, "work": 100.0 }),
            "base"
        )
    );
    assert_eq!(
        swarm.result("1", 5),
        valid_metrics_leg(
            5,
            json!(1),
            json!(1),
            json!(2),
            json!({ "ct_excess": 0.0, "gap": 8.5, "work": 85.25 }),
            "s5"
        )
    );
    assert!(swarm.result("1", 5).get("measure").is_none());
    assert!(swarm.events_named("record").is_empty());
    assert!(swarm.events_named("record_none").is_empty());
    let frontiers: Vec<Value> = swarm
        .events_named("frontier")
        .into_iter()
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(
        frontiers,
        [
            json!([0]),
            json!([0, 1]),
            json!([4]),
            json!([4, 5]),
            json!([4, 5, 7])
        ]
    );
    assert_eq!(
        read(&swarm.work(1, "verdict1")),
        "Submission 1 is valid (frontier): ct_excess=0 gap=4 work=90. Notes: \"s1\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict2")),
        "Submission 1 is valid: ct_excess=2 gap=4 work=95. Notes: \"s2\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict3")),
        "Submission 2 is valid: ct_excess=0 gap=4 work=90. Notes: \"s3\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict4")),
        "Submission 3 is valid (frontier): ct_excess=0 gap=6 work=80. Notes: \"s4\"\n"
    );
    assert_eq!(
        read(&swarm.work(1, "verdict5")),
        "Submission 2 is valid (frontier): ct_excess=0 gap=8.5 work=85.25. Notes: \"s5\"\n"
    );
    let after_s1: Value =
        serde_json::from_str(&read(&swarm.work(2, "frontier_after_s1.json"))).expect("after s1");
    assert_eq!(
        after_s1,
        json!([
            { "id": 0, "metrics": { "ct_excess": 1.0, "gap": 5.0, "work": 100.0 } },
            { "id": 1, "metrics": { "ct_excess": 0.0, "gap": 4.0, "work": 90.0 } },
        ])
    );
    let after_s4: Value =
        serde_json::from_str(&read(&swarm.work(1, "frontier_after_s4.json"))).expect("after s4");
    assert_eq!(
        after_s4,
        json!([
            { "id": 4, "metrics": { "ct_excess": 0.0, "gap": 6.0, "work": 80.0 } },
        ])
    );
    let final_frontier: Value =
        serde_json::from_str(&read(&swarm.work(2, "frontier_final.json"))).expect("final frontier");
    assert_eq!(
        final_frontier,
        json!([
            { "id": 4, "metrics": { "ct_excess": 0.0, "gap": 6.0, "work": 80.0 } },
            { "id": 5, "metrics": { "ct_excess": 0.0, "gap": 8.5, "work": 85.25 } },
            { "id": 7, "metrics": { "ct_excess": 0.0, "gap": 7.0, "work": 82.0 } },
        ])
    );
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n\
         4\tvalid\tct_excess=0 gap=7 work=82\tfrontier\t\"s7\"\n\
         3\tinvalid (scientific)\t-\t-\t\"broken\"\n\
         2\tvalid\tct_excess=0 gap=8.5 work=85.25\tfrontier\t\"s5\"\n\
         1\tvalid\tct_excess=0 gap=4 work=90\t-\t\"s1\"\n"
    );
    let status = swarm.status();
    assert!(!status.contains("\nrecord\t"), "{status}");
    assert!(
        status.contains(
            "\nsubmissions\t7\n\
             frontier\tresult 4, agent 2, ct_excess=0 gap=6 work=80\n\
             frontier\tresult 5, agent 1, ct_excess=0 gap=8.5 work=85.25\n\
             frontier\tresult 7, agent 1, ct_excess=0 gap=7 work=82\n"
        ),
        "{status}"
    );
    assert!(
        status.ends_with(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tfrontier\tidle\toutput\n\
             1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t4\t3\t2\t-\tnone\n\
             2\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t3\t3\t1\t-\tnone\n"
        ),
        "{status}"
    );
}

#[test]
fn frontier_out_of_order_tied_judgments_keep_the_lower_submission_number() {
    let swarm = Swarm::new(&[
        r#"
printf '%s\n' 'hold a {"valid":true,"metrics":{"a":1,"b":10},"notes":"ok"}' > answer
submit answer > sub1
await test -e $ROOT/done
results > listing
exit 1"#,
        r#"
await test -e "$PACKAGE/started-a"
printf '%s\n' '{"valid":true,"metrics":{"a":1,"b":10},"notes":"ok"}' > answer
submit answer > sub2
touch $ROOT/sub2-done
exit 1"#,
    ])
    .judge_metrics(json!({ "a": "lower", "b": "higher" }))
    .with("judge_concurrency", json!(2));
    let child = swarm.spawn();
    wait_for("submission 2 to finish first and hold the frontier", || {
        swarm.root.join("sub2-done").exists() && swarm.events_named("frontier").len() == 1
    });
    assert_eq!(swarm.events_named("frontier")[0]["numbers"], json!([2]));
    std::fs::write(swarm.package.join("open-a"), "").expect("open gate a");
    wait_for(
        "submission 1 to finish and take the frontier on tie",
        || swarm.run.join("results/1/1.json").exists() && swarm.events_named("frontier").len() == 2,
    );
    std::fs::write(swarm.root.join("done"), "").expect("release agent 1");
    finished(child);
    assert_eq!(swarm.end()["reason"], "agents_ended");
    let frontiers: Vec<Value> = swarm
        .events_named("frontier")
        .into_iter()
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(frontiers, [json!([2]), json!([1])]);
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n\
         1\tvalid\ta=1 b=10\tfrontier\t\"ok\"\n"
    );
    let status = swarm.status();
    assert!(
        status.contains("\nfrontier\tresult 1, agent 1, a=1 b=10\n"),
        "{status}"
    );
    assert!(!status.contains("result 2"), "{status}");
}

#[test]
fn frontier_sharing_none_isolates_verdicts_and_results_and_bwrap_omits_record() {
    let isolated = Swarm::new(&[
        r#"
printf '%s\n' '{"valid":true,"metrics":{"a":1,"b":100},"notes":"best"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict1
exit 1"#,
        r#"
await test -e one-judged
ls "$SMENOS_RUN" > seen_iso
printf '%s\n' '{"valid":true,"metrics":{"a":5,"b":20},"notes":"own-good"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict2
printf '%s\n' '{"valid":true,"metrics":{"a":6,"b":15},"notes":"own-worse"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict3
results > listing
exit 1"#,
    ])
    .judge_metrics(json!({ "a": "lower", "b": "higher" }))
    .starting_record(r#"{"valid":true,"metrics":{"a":10,"b":10},"notes":"base"}"#)
    .with("isolated", json!(true))
    .with("sandbox", json!("bwrap"));
    let child = isolated.spawn();
    wait_for("agent 1 submission to be judged", || {
        isolated.run.join("results/1/1.json").exists() && isolated.work(2, ".").exists()
    });
    std::fs::write(isolated.work(2, "one-judged"), "").expect("release agent 2");
    finished(child);
    assert_eq!(isolated.end()["reason"], "agents_ended");
    assert!(!isolated.run.join("record").exists());
    assert_eq!(read(&isolated.work(2, "seen_iso")), "agents\nbin\nsubmit\n");
    assert_eq!(
        read(&isolated.work(1, "verdict1")),
        "Submission 1 is valid (frontier): a=1 b=100. Notes: \"best\"\n"
    );
    assert_eq!(
        read(&isolated.work(2, "verdict2")),
        "Submission 1 is valid (frontier): a=5 b=20. Notes: \"own-good\"\n"
    );
    assert_eq!(
        read(&isolated.work(2, "verdict3")),
        "Submission 2 is valid: a=6 b=15. Notes: \"own-worse\"\n"
    );
    assert_eq!(
        read(&isolated.work(2, "listing")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n\
         2\tvalid\ta=6 b=15\t-\t\"own-worse\"\n\
         1\tvalid\ta=5 b=20\tfrontier\t\"own-good\"\n"
    );
    let status = isolated.status();
    assert!(
        status.contains("\nfrontier\tresult 1, agent 1, a=1 b=100\n"),
        "{status}"
    );
    assert!(
        status.ends_with(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tfrontier\tidle\toutput\n\
             1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t1\t1\t1\t-\tnone\n\
             2\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t2\t2\t-\t-\tnone\n"
        ),
        "{status}"
    );

    let folder = Swarm::new(&[r#"
ls "$SMENOS_RUN" > seen
exit 1"#])
    .judge_metrics(json!({ "a": "lower" }))
    .with("sandbox", json!("bwrap"));
    folder.ended("agents_ended");
    assert!(!folder.run.join("record").exists());
    assert_eq!(
        read(&folder.work(1, "seen")),
        "agents\nbin\nfrontier\nsubmit\n"
    );
}

#[test]
fn frontier_withdrawals_and_continue_restore_frontier_cleanly() {
    let swarm = Swarm::new(&[
        r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    printf '%s\n' '{"valid":true,"metrics":{"a":2,"b":5},"notes":"s1"}' > answer
    n=$(submit answer); await judged "$n"
    printf '%s\n' '{"valid":true,"metrics":{"a":1,"b":10},"notes":"s2"}' > answer
    n=$(submit answer); await judged "$n"
    touch $ROOT/p1-submitted
    w2() { ls "$session"/inbox/*-withdrawn-2.md; }
    await w2
    cat "$session"/inbox/*-withdrawn-2.md > withdrawn2
    results > listing_p1
    ;;
2)
    ;;
3)
    await test -e $ROOT/p3-go
    cp "$SMENOS_RUN/frontier/frontier.json" one_empty_frontier.json
    ls "$SMENOS_RUN/frontier" | sort > one_empty_entries
    printf '%s\n' '{"valid":true,"metrics":{"a":3,"b":4},"notes":"s6"}' > answer
    n=$(submit answer); await judged "$n"
    touch $ROOT/p3-s6
    ;;
esac
exit 1"#,
        r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    await test -e $ROOT/p1-submitted
    printf '%s\n' '{"valid":false,"notes":"refuted 2","withdraws":[2]}' > answer
    n=$(submit answer); await judged "$n"
    ;;
2)
    ;;
3)
    printf '%s\n' '{"valid":false,"notes":"refuted 1","withdraws":[1]}' > answer
    n=$(submit answer); await judged "$n"
    printf '%s\n' '{"valid":false,"notes":"still bad"}' > answer
    n=$(submit answer); await judged "$n"
    touch $ROOT/p3-empty
    await test -e $ROOT/p3-s6
    cp "$SMENOS_RUN/frontier/frontier.json" two_final_frontier.json
    ls "$SMENOS_RUN/frontier" | sort > two_final_entries
    ;;
esac
exit 1"#,
    ])
    .judge_metrics(json!({ "a": "lower", "b": "higher" }));
    swarm.ended("agents_ended");
    assert_eq!(
        swarm.result("1", 2),
        withdrawn_metrics(2, json!(1), json!({ "a": 1.0, "b": 10.0 }), "s2", 3)
    );
    assert_eq!(
        read(&swarm.work(1, "withdrawn2")),
        "Submission 2 was withdrawn.\n"
    );
    assert_eq!(
        read(&swarm.work(1, "listing_p1")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n\
         2\twithdrawn\ta=1 b=10\t-\t\"s2\"\n\
         1\tvalid\ta=2 b=5\tfrontier\t\"s1\"\n"
    );
    let p1_frontiers: Vec<Value> = swarm
        .events_named("frontier")
        .into_iter()
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(p1_frontiers, [json!([1]), json!([2]), json!([1])]);
    let status_p1 = swarm.status();
    assert!(
        status_p1.contains("\nfrontier\tresult 1, agent 1, a=2 b=5\n"),
        "{status_p1}"
    );
    assert!(
        status_p1.ends_with(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tfrontier\tidle\toutput\n\
             1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t2\t1\t1\t-\tnone\n\
             2\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t1\t0\t-\t-\tnone\n"
        ),
        "{status_p1}"
    );

    swarm.continued("agents_ended");
    let p2_frontiers: Vec<Value> = swarm
        .events_named("frontier")
        .into_iter()
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(p2_frontiers, [json!([1]), json!([2]), json!([1])]);

    let child = swarm.start("continue");
    wait_for("frontier to become empty in part 3", || {
        swarm.root.join("p3-empty").exists()
    });
    let status_empty = swarm.status();
    assert!(
        status_empty.contains("\nfrontier\tnone\n"),
        "{status_empty}"
    );
    assert_eq!(swarm.events_named("frontier").len(), 4);
    std::fs::write(swarm.root.join("p3-go"), "").expect("let agent 1 submit s6");
    finished(child);
    assert_eq!(swarm.last_end()["reason"], "agents_ended");
    let p3_frontiers: Vec<Value> = swarm
        .events_named("frontier")
        .into_iter()
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(
        p3_frontiers,
        [json!([1]), json!([2]), json!([1]), json!([]), json!([6])]
    );
    let empty_frontier: Value =
        serde_json::from_str(&read(&swarm.work(1, "one_empty_frontier.json"))).expect("empty");
    assert_eq!(empty_frontier, json!([]));
    assert_eq!(read(&swarm.work(1, "one_empty_entries")), "frontier.json\n");
    let final_frontier: Value =
        serde_json::from_str(&read(&swarm.work(2, "two_final_frontier.json"))).expect("final");
    assert_eq!(
        final_frontier,
        json!([{ "id": 6, "metrics": { "a": 3.0, "b": 4.0 } }])
    );
    assert_eq!(
        read(&swarm.work(2, "two_final_entries")),
        "6\nfrontier.json\n"
    );
    let status_p3 = swarm.status();
    assert!(
        status_p3.contains("\nfrontier\tresult 6, agent 1, a=3 b=4\n"),
        "{status_p3}"
    );
    assert!(
        status_p3.ends_with(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tfrontier\tidle\toutput\n\
             1\t-\tended: exit 1 after 0 restarts\t3\t$0.00\t3\t1\t1\t-\tnone\n\
             2\t-\tended: exit 1 after 0 restarts\t3\t$0.00\t3\t0\t-\t-\tnone\n"
        ),
        "{status_p3}"
    );
}

#[test]
fn role_overrides_validation_refuses_invalid_values() {
    let base = Swarm::new(&["exit 1"]);
    let brief = base.brief("role.md", b"Focus on proofs.\n");
    for (key, value, expected) in [
        ("model", json!(""), "model is blank"),
        ("model", json!("   \t "), "model is blank"),
        ("reasoning_effort", json!(""), "reasoning_effort is blank"),
        (
            "reasoning_effort",
            json!(" \n "),
            "reasoning_effort is blank",
        ),
        (
            "roles",
            json!([{ "name": "scout", "count": 1, "brief": brief, "model": "" }]),
            "the model of role \"scout\" is blank",
        ),
        (
            "roles",
            json!([{ "name": "scout", "count": 1, "brief": brief, "model": "  " }]),
            "the model of role \"scout\" is blank",
        ),
        (
            "roles",
            json!([{ "name": "scout", "count": 1, "brief": brief, "reasoning_effort": "" }]),
            "the reasoning_effort of role \"scout\" is blank",
        ),
        (
            "roles",
            json!([{ "name": "scout", "count": 1, "brief": brief, "reasoning_effort": "\t" }]),
            "the reasoning_effort of role \"scout\" is blank",
        ),
        (
            "roles",
            json!([{
                "name": "scout",
                "count": 1,
                "brief": brief,
                "prices": { "input": -1.0, "cached_input": 0.5, "output": 2.0 },
            }]),
            "prices.input of role \"scout\" is -1; give dollars per million tokens, zero or more",
        ),
        (
            "roles",
            json!([{
                "name": "scout",
                "count": 1,
                "brief": brief,
                "prices": { "input": 1.0, "cached_input": -0.25, "output": 2.0 },
            }]),
            "prices.cached_input of role \"scout\" is -0.25; give dollars per million tokens, zero or more",
        ),
        (
            "roles",
            json!([{
                "name": "scout",
                "count": 1,
                "brief": brief,
                "prices": { "input": 1.0, "cached_input": 0.5, "output": -3.0 },
            }]),
            "prices.output of role \"scout\" is -3; give dollars per million tokens, zero or more",
        ),
        (
            "roles",
            json!([{
                "name": "scout",
                "count": 1,
                "brief": brief,
                "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0, "extra": 0.0 },
            }]),
            "unknown field `extra`",
        ),
        (
            "roles",
            json!([{
                "name": "scout",
                "count": 1,
                "brief": brief,
                "mount_results": false,
            }]),
            "unknown field `mount_results`",
        ),
        (
            "roles",
            json!([{
                "name": "scout",
                "count": 1,
                "brief": brief,
                "mount_results": true,
            }]),
            "unknown field `mount_results`",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).with(key, value);
        let error = swarm.refused();
        assert!(error.contains(expected), "{key}: {error}");
        assert!(!swarm.run.join("journal.jsonl").exists());
    }

    let ok_swarm = Swarm::new(&["exit 1"]);
    let ok_brief = ok_swarm.brief("ok.md", b"Valid role brief.\n");
    let ok_swarm = ok_swarm.with(
        "roles",
        json!([{
            "name": "scout",
            "count": 1,
            "brief": ok_brief,
        }]),
    );
    ok_swarm.ended("agents_ended");
}

#[test]
fn role_overrides_model_reasoning_effort_and_prices_propagate_to_agents_budget_and_status() {
    let agent_one = format!(
        r#"
cp "$session/config.json" seen_config.json
if [ -e "$ROOT/hold_one" ]; then
    await test -e "$ROOT/agent2_part2_seen"
    {MODEL_CALL}
    idle
fi
{MODEL_CALL}
exit 1"#
    );
    let agent_other = format!(
        r#"
echo start >> starts
cp "$session/config.json" seen_config.json
if [ "$(wc -l < starts)" -eq 1 ]; then
    {MODEL_CALL}
else
    touch "$ROOT/agent${{SMENOS_AGENT}}_part2_seen"
fi
exit 1"#
    );
    let swarm = Swarm::new(&[&agent_one, &agent_other, &agent_other, &agent_other]);
    let explorer = swarm.brief("explorer.md", b"Explore fast.\n");
    let builder = swarm.brief("builder.md", b"Build carefully.\n");
    let verifier = swarm.brief("verifier.md", b"Verify thoroughly.\n");
    let explorer_local = swarm.brief("explorer-local.md", b"Explore locally.\n");
    let swarm = swarm.with("budget_dollars", json!(5.0)).with(
        "roles",
        json!([
            {
                "name": "explorer",
                "count": 1,
                "brief": explorer,
                "model": "model-explorer",
                "reasoning_effort": "low",
                "prices": { "input": 2.0, "cached_input": 1.0, "output": 4.0 },
            },
            {
                "name": "builder",
                "count": 1,
                "brief": builder,
                "model": "model-builder",
            },
            {
                "name": "verifier",
                "count": 1,
                "brief": verifier,
            },
            {
                "name": "explorer",
                "count": 1,
                "brief": explorer_local,
                "model": "model-local",
                "reasoning_effort": "none",
                "prices": { "input": 0.0, "cached_input": 0.0, "output": 0.0 },
            },
        ]),
    );
    swarm.ended("agents_ended");
    assert_eq!(swarm.end()["spend_dollars"], 2.0);

    for (agent, expected_model, expected_effort) in [
        (1, "model-explorer", "low"),
        (2, "model-builder", "high"),
        (3, "model-under-test", "high"),
        (4, "model-local", "none"),
    ] {
        let cfg: Value =
            serde_json::from_str(&read(&swarm.work(agent, "seen_config.json"))).expect("config");
        assert_eq!(
            cfg,
            json!({
                "model": expected_model,
                "reasoning_effort": expected_effort,
                "workdir": "work",
                "auth_file": swarm.root.join("auth/auth.json"),
                "api_base": "http://model.invalid",
                "bash_timeout_seconds": 60,
                "bash_timeout_seconds_max": 300,
                "bash_output_bytes_max": 40000,
                "context_window_tokens": 272000,
                "model_call_seconds_max": 900,
                "retries": 3,
                "retry_wait_seconds": 10,
                "refusals_max": 3,
            })
        );
    }

    let status = swarm.status();
    assert!(status.contains("\nspend\t$2.00 / $5.00\n"), "{status}");
    assert!(
        status.ends_with(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\texplorer\tended: exit 1 after 0 restarts\t1\t$1.00\t0\t0\t-\t-\tnone\n\
             2\tbuilder\tended: exit 1 after 0 restarts\t1\t$0.50\t0\t0\t-\t-\tnone\n\
             3\tverifier\tended: exit 1 after 0 restarts\t1\t$0.50\t0\t0\t-\t-\tnone\n\
             4\texplorer\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    swarm.replace(1);
    let status_after_replace = swarm.status();
    assert!(
        status_after_replace.contains("\nspend\t$2.00 / $5.00\n"),
        "{status_after_replace}"
    );
    assert!(
        status_after_replace.contains("\n1\texplorer\tended: exit 1 after 0 restarts\t1\t$1.00\t"),
        "{status_after_replace}"
    );

    std::fs::write(swarm.root.join("hold_one"), "").expect("hold agent 1");
    let swarm = swarm.with("budget_dollars", json!(3.0)).with(
        "roles",
        json!([
            {
                "name": "explorer",
                "count": 1,
                "brief": explorer,
                "model": "model-explorer-v2",
                "reasoning_effort": "medium",
                "prices": { "input": 2.0, "cached_input": 1.0, "output": 4.0 },
            },
            {
                "name": "builder",
                "count": 1,
                "brief": builder,
                "model": "model-builder",
                "reasoning_effort": "minimal",
            },
            {
                "name": "verifier",
                "count": 1,
                "brief": verifier,
            },
            {
                "name": "explorer",
                "count": 1,
                "brief": explorer_local,
                "model": "model-local",
                "reasoning_effort": "none",
                "prices": { "input": 0.0, "cached_input": 0.0, "output": 0.0 },
            },
        ]),
    );
    swarm.continued("budget");
    assert_eq!(swarm.last_end()["spend_dollars"], 3.0);

    let cfg1: Value =
        serde_json::from_str(&read(&swarm.work(1, "seen_config.json"))).expect("config 1");
    assert_eq!(cfg1["model"], "model-explorer-v2");
    assert_eq!(cfg1["reasoning_effort"], "medium");
    let cfg2: Value =
        serde_json::from_str(&read(&swarm.work(2, "seen_config.json"))).expect("config 2");
    assert_eq!(cfg2["model"], "model-builder");
    assert_eq!(cfg2["reasoning_effort"], "minimal");

    let final_status = swarm.status();
    assert!(
        final_status.contains("\nspend\t$3.00 / $3.00\n"),
        "{final_status}"
    );
    assert!(
        final_status.contains("\n1\texplorer\tstopped\t2\t$2.00\t"),
        "{final_status}"
    );
    assert!(
        final_status
            .lines()
            .any(|line| line.starts_with("2\tbuilder\t") && line.contains("\t$0.50\t0\t0\t-\t")),
        "{final_status}"
    );
    assert!(
        final_status
            .lines()
            .any(|line| line.starts_with("3\tverifier\t") && line.contains("\t$0.50\t0\t0\t-\t")),
        "{final_status}"
    );
    assert!(
        final_status
            .lines()
            .any(|line| line.starts_with("4\texplorer\t") && line.contains("\t$0.00\t0\t0\t-\t")),
        "{final_status}"
    );
}

#[test]
fn role_mount_results_false_under_bwrap_hides_payloads_while_keeping_metadata_live() {
    let frontier_swarm = Swarm::new(&[
        r#"
cat "$SMENOS_RUN/frontier/0/answer" > pkg_payload
printf '{"valid":true,"metrics":{"gap":1.5,"work":20.0},"notes":"builder hit"}\n' > answer
n=$(submit answer)
await judged "$n"
cat "$SMENOS_RUN/frontier/1/answer" > own_payload
results > list_a1
exit 1"#,
        r#"
has_two() { grep -q '"id": 1' "$SMENOS_RUN/frontier/frontier.json" 2>/dev/null; }
await has_two
cp "$SMENOS_RUN/frontier/frontier.json" seen_frontier.json
ls "$SMENOS_RUN" | sort > seen_root
results > list_out
for path in \
    "$SMENOS_RUN/config.json" \
    "$SMENOS_RUN/results" \
    "$SMENOS_RUN/results/package/0/answer" \
    "$SMENOS_RUN/results/1/1/answer" \
    "$SMENOS_RUN/results-meta" \
    "$SMENOS_RUN/shared"; do
    if [ -e "$path" ]; then
        echo "EXISTS:$path" >> leaks
    fi
done
if cat "$SMENOS_RUN/results/package/0/answer" 2> pkg_err; then
    echo "READ_PKG" >> leaks
fi
if cat "$SMENOS_RUN/results/1/1/answer" 2> a1_err; then
    echo "READ_A1" >> leaks
fi
if (echo forged > "$SMENOS_RUN/frontier/frontier.json") 2>/dev/null; then
    echo "WROTE_BATON" >> leaks
fi
exit 1"#,
    ])
    .judge_metrics(json!({ "gap": "lower", "work": "lower" }))
    .starting_record(
        "{\"valid\":true,\"metrics\":{\"gap\":5.0,\"work\":10.0},\"notes\":\"seed\"}\n",
    )
    .with("sandbox", json!("bwrap"));
    let builder_brief = frontier_swarm.brief("builder.md", b"Build solutions.\n");
    let bib_brief = frontier_swarm.brief("bib.md", b"Survey literature without raw results.\n");
    let frontier_swarm = frontier_swarm.with(
        "roles",
        json!([
            { "name": "builder", "count": 1, "brief": builder_brief },
            { "name": "bibliographer", "count": 1, "brief": bib_brief },
        ]),
    );
    frontier_swarm.ended("agents_ended");

    assert!(
        read(&frontier_swarm.work(1, "pkg_payload")).contains("\"gap\":5.0"),
        "{}",
        read(&frontier_swarm.work(1, "pkg_payload"))
    );
    assert!(
        read(&frontier_swarm.work(1, "own_payload")).contains("builder hit"),
        "{}",
        read(&frontier_swarm.work(1, "own_payload"))
    );
    assert!(
        !frontier_swarm.work(2, "leaks").exists(),
        "unexpected leak: {}",
        read(&frontier_swarm.work(2, "leaks"))
    );
    assert!(
        read(&frontier_swarm.work(2, "pkg_err")).contains("No such file or directory"),
        "{}",
        read(&frontier_swarm.work(2, "pkg_err"))
    );
    assert!(
        read(&frontier_swarm.work(2, "a1_err")).contains("No such file or directory"),
        "{}",
        read(&frontier_swarm.work(2, "a1_err"))
    );
    assert_eq!(
        read(&frontier_swarm.work(2, "seen_root")),
        "agents\nbin\nfrontier\nsubmit\n"
    );
    let seen_frontier_raw = read(&frontier_swarm.work(2, "seen_frontier.json"));
    assert!(
        !seen_frontier_raw.contains("notes") && !seen_frontier_raw.contains("builder hit"),
        "{seen_frontier_raw}"
    );
    let seen_frontier: Value = serde_json::from_str(&seen_frontier_raw).expect("frontier.json");
    assert_eq!(
        seen_frontier,
        json!([
            { "id": 0, "metrics": { "gap": 5.0, "work": 10.0 } },
            { "id": 1, "metrics": { "gap": 1.5, "work": 20.0 } },
        ])
    );
    assert_eq!(
        read(&frontier_swarm.work(1, "list_a1")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n\
         1\tvalid\tgap=1.5 work=20\tfrontier\t\"builder hit\"\n"
    );
    assert_eq!(
        read(&frontier_swarm.work(2, "list_out")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n"
    );

    let task1 = read(&frontier_swarm.run.join("agents/1/task.md"));
    assert!(
        task1.contains("The current non-dominated frontier metadata (frontier.json) and entry directories (<id>/) are read-only in"),
        "{task1}"
    );
    assert!(
        !task1.contains("The judged submissions and their files are in"),
        "{task1}"
    );
    let task2 = read(&frontier_swarm.run.join("agents/2/task.md"));
    assert!(
        task2.contains("The current non-dominated frontier metadata (frontier.json) and entry directories (<id>/) are read-only in"),
        "{task2}"
    );

    let folder_swarm = Swarm::new(&[
        r#"
cat "$SMENOS_RUN/record/answer" > pkg
echo 3 > answer
n=$(submit answer)
await judged "$n"
cat "$SMENOS_RUN/record/answer" > rec
touch a1_done
exit 1"#,
        r#"
rec_updated() { grep -qx 3 "$SMENOS_RUN/record/answer" 2>/dev/null; }
await rec_updated
cp "$SMENOS_RUN/record/record.json" seen_rec.json
ls "$SMENOS_RUN" | sort > seen_root
results > listing
for path in \
    "$SMENOS_RUN/config.json" \
    "$SMENOS_RUN/results" \
    "$SMENOS_RUN/results/package/0/answer" \
    "$SMENOS_RUN/results/1/1/answer" \
    "$SMENOS_RUN/results-meta" \
    "$SMENOS_RUN/shared"; do
    if [ -e "$path" ]; then
        echo "EXISTS:$path" >> leaks
    fi
done
exit 1"#,
    ])
    .starting_record("9\n")
    .with("sandbox", json!("bwrap"));
    let fb1 = folder_swarm.brief("b.md", b"Build.\n");
    let fb2 = folder_swarm.brief("a.md", b"Analyze.\n");
    let folder_swarm = folder_swarm.with(
        "roles",
        json!([
            { "name": "builder", "count": 1, "brief": fb1 },
            { "name": "analyst", "count": 1, "brief": fb2 },
        ]),
    );
    folder_swarm.ended("agents_ended");

    assert_eq!(read(&folder_swarm.work(1, "rec")), "3\n");
    assert_eq!(read(&folder_swarm.work(1, "pkg")), "9\n");
    assert!(
        !folder_swarm.work(2, "leaks").exists(),
        "{}",
        read(&folder_swarm.work(2, "leaks"))
    );
    assert_eq!(
        read(&folder_swarm.work(2, "seen_root")),
        "agents\nbin\nrecord\nsubmit\n"
    );
    let seen_rec: Value =
        serde_json::from_str(&read(&folder_swarm.work(2, "seen_rec.json"))).expect("record.json");
    assert_eq!(seen_rec, json!({ "id": 1, "measure": 3.0 }));
    assert_eq!(
        read(&folder_swarm.work(2, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n"
    );

    let none_swarm = Swarm::new(&[
        r#"
echo 5 > answer
n=$(submit answer)
await judged "$n"
exit 1"#,
        r#"
echo 4 > answer
n=$(submit answer)
await judged "$n"
ls "$SMENOS_RUN" | sort > seen_root
results > listing
for path in \
    "$SMENOS_RUN/record" \
    "$SMENOS_RUN/results" \
    "$SMENOS_RUN/results-meta" \
    "$SMENOS_RUN/config.json"; do
    if [ -e "$path" ]; then
        echo "EXISTS:$path" >> leaks
    fi
done
exit 1"#,
    ])
    .starting_record("9\n")
    .with("isolated", json!(true))
    .with("sandbox", json!("bwrap"));
    let nb1 = none_swarm.brief("nb1.md", b"Worker 1.\n");
    let nb2 = none_swarm.brief("nb2.md", b"Worker 2.\n");
    let none_swarm = none_swarm.with(
        "roles",
        json!([
            { "name": "worker", "count": 1, "brief": nb1 },
            { "name": "blind", "count": 1, "brief": nb2 },
        ]),
    );
    none_swarm.ended("agents_ended");

    assert!(
        !none_swarm.work(2, "leaks").exists(),
        "{}",
        read(&none_swarm.work(2, "leaks"))
    );
    assert_eq!(
        read(&none_swarm.work(2, "seen_root")),
        "agents\nbin\nsubmit\n"
    );
    assert_eq!(
        read(&none_swarm.work(2, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         1\tvalid\t4\trecord\t\"ok\"\n"
    );
}

#[test]
fn existing_roles_continue_and_sync_results_meta_cleanly() {
    let swarm = Swarm::new(&[
        r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    echo 5 > answer
    submit answer > /dev/null
    await judged 1
    exit 1
    ;;
2)
    exit 1
    ;;
3)
    echo "withdraw 4 [1]" > answer
    submit answer > /dev/null
    await judged 2
    results > listing_a1_part3
    exit 1
    ;;
esac"#,
        r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    exit 1
    ;;
2)
    results > listing_part2
    cat "$SMENOS_RUN/record/answer" > payload_part2
    cp "$SMENOS_RUN/record/record.json" meta_part2.json
    exit 1
    ;;
3)
    cat "$session"/inbox/*-continues.md > continues_part3
    cp "$session/config.json" config_part3.json
    rec_updated() { grep -q '"id": 2' "$SMENOS_RUN/record/record.json" 2>/dev/null; }
    await rec_updated
    cp "$SMENOS_RUN/record/record.json" meta_part3.json
    for path in \
        "$SMENOS_RUN/results" \
        "$SMENOS_RUN/results-meta" \
        "$SMENOS_RUN/config.json" \
        "$SMENOS_RUN/shared"; do
        if [ -e "$path" ]; then
            echo "EXISTS:$path" >> leaks_part3
        fi
    done
    exit 1
    ;;
esac"#,
    ])
    .starting_record("9\n")
    .with("sandbox", json!("bwrap"));
    let builder = swarm.brief("builder.md", b"Build.\n");
    let analyst = swarm.brief("analyst.md", b"Analyze.\n");
    let swarm = swarm.with(
        "roles",
        json!([
            { "name": "builder", "count": 1, "brief": builder },
            { "name": "analyst", "count": 1, "brief": analyst.clone() },
        ]),
    );
    swarm.ended("agents_ended");
    assert_eq!(
        swarm.events_named("start")[0]["roles"],
        json!(["builder", "analyst"])
    );
    assert!(!swarm.run.join("results-meta").exists());

    let _ = std::fs::remove_dir_all(swarm.run.join("record"));
    swarm.continued("agents_ended");
    assert_eq!(read(&swarm.work(2, "payload_part2")), "5\n");
    let meta_part2: Value =
        serde_json::from_str(&read(&swarm.work(2, "meta_part2.json"))).expect("meta part2");
    assert_eq!(meta_part2, json!({ "id": 1, "measure": 5.0 }));
    assert_eq!(
        read(&swarm.work(2, "listing_part2")),
        "number\tverdict\tmeasure\trecord\tnotes\n"
    );

    std::fs::write(&analyst, "Analyze updated.\n").expect("update analyst brief");
    let swarm = swarm.with(
        "roles",
        json!([
            { "name": "builder", "count": 1, "brief": builder },
            {
                "name": "analyst",
                "count": 1,
                "brief": analyst,
                "model": "model-analyst",
                "reasoning_effort": "low",
            },
        ]),
    );
    swarm.continued("agents_ended");

    assert!(
        !swarm.work(2, "leaks_part3").exists(),
        "{}",
        read(&swarm.work(2, "leaks_part3"))
    );
    let cfg: Value =
        serde_json::from_str(&read(&swarm.work(2, "config_part3.json"))).expect("config part3");
    assert_eq!(cfg["model"], "model-analyst");
    assert_eq!(cfg["reasoning_effort"], "low");
    assert!(
        read(&swarm.work(2, "continues_part3")).contains("task.md changed"),
        "{}",
        read(&swarm.work(2, "continues_part3"))
    );
    let meta_part3: Value =
        serde_json::from_str(&read(&swarm.work(2, "meta_part3.json"))).expect("meta part3");
    assert_eq!(meta_part3, json!({ "id": 2, "measure": 4.0 }));
    assert_eq!(
        read(&swarm.work(1, "listing_a1_part3")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         2\tvalid\t4\trecord\t\"ok\"\n\
         1\twithdrawn\t5\t-\t\"ok\"\n"
    );
}

#[test]
fn swarm_status_last_move_tracks_active_time_and_excludes_crash_gap_and_agent_replaced() {
    let frontier_run = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    exit 1
    ;;
2)
    printf '%s\n' '{"valid":true,"metrics":{"work":50,"gap":5},"notes":"first"}' > answer
    submit answer > /dev/null
    await judged 1
    exit 1
    ;;
3)
    printf '%s\n' '{"valid":true,"metrics":{"work":40,"gap":6},"notes":"second"}' > answer
    submit answer > /dev/null
    await judged 2
    exit 1
    ;;
esac"#])
    .judge_metrics(json!({ "work": "lower", "gap": "higher" }));

    frontier_run.ended("agents_ended");
    let nl_status_1 = frontier_run.status();
    assert!(
        nl_status_1.contains("\nfrontier\tnone\nlast_move\tnone\n"),
        "{nl_status_1}"
    );

    frontier_run.continued("agents_ended");
    let mut nl_lines = Vec::new();
    let mut start_seen = 0_u64;
    for mut event in frontier_run.events() {
        let name = event["event"].as_str().expect("event name").to_owned();
        if name == "start" {
            start_seen += 1;
        }
        let ts = match (start_seen, name.as_str()) {
            (1, "start") => 1_000_u64,
            (1, "end") => 1_300_u64,
            (1, _) => 1_100_u64,
            (2, "start") => 10_000_u64,
            (2, "frontier") => 10_120_u64,
            (2, "end") => 10_600_u64,
            (2, _) => 10_120_u64,
            _ => 10_600_u64,
        };
        event["at"] = json!(ts);
        nl_lines.push(event.to_string());
    }
    std::fs::write(
        frontier_run.run.join("journal.jsonl"),
        format!("{}\n", nl_lines.join("\n")),
    )
    .expect("rewrite frontier journal");

    let nl_status_2 = frontier_run.status();
    assert!(
        nl_status_2.contains("\nlast_move\t8m ago\n"),
        "active age after frontier move at 10120 until end at 10600 is 8m: {nl_status_2}"
    );

    frontier_run.continued("agents_ended");
    let nl_status_3 = frontier_run.status();
    assert!(
        nl_status_3.contains("\nlast_move\t0m ago\n"),
        "new frontier movement in part 3 resets last_move to 0m ago: {nl_status_3}"
    );

    let swarm = Swarm::new(&["exit 1"]).starting_record("10\n");

    swarm.ended("agents_ended");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs();
    let part1_start = now - 7_200;
    let part1_record = part1_start + 60;
    let part1_last_active = part1_start + 120;
    let offline_replace = part1_start + 3_600;

    let mut crashed_journal = Vec::new();
    for mut event in swarm.events() {
        let name = event["event"].as_str().expect("event name").to_owned();
        if name == "end" {
            continue;
        }
        let ts = match name.as_str() {
            "start" => part1_start,
            "result" | "record" => part1_record,
            _ => part1_last_active,
        };
        event["at"] = json!(ts);
        crashed_journal.push(event.to_string());
    }
    crashed_journal.push(
        json!({
            "event": "agent_replaced",
            "at": offline_replace,
            "agent": 1,
            "dollars": 0.0,
        })
        .to_string(),
    );
    std::fs::write(
        swarm.run.join("journal.jsonl"),
        format!("{}\n", crashed_journal.join("\n")),
    )
    .expect("write crashed journal");

    swarm.continued("agents_ended");

    let ends = swarm.events_named("end");
    assert_eq!(ends.len(), 2, "{ends:?}");
    assert_eq!(ends[0]["reason"], "interrupted", "{}", ends[0]);
    assert_eq!(
        ends[0]["at"].as_u64(),
        Some(part1_last_active),
        "synthetic end must close crashed part at last_event_at, not continue wall time: {}",
        ends[0]
    );

    let swarm_status = swarm.status();
    assert!(
        swarm_status.contains("\nlast_move\t1m ago\n"),
        "swarm status last_move must exclude 2h crash gap: {swarm_status}"
    );
}

#[test]
fn role_provider_overrides_are_validated() {
    let brief = "Work carefully.\n";
    let base = Swarm::new(&["exit 1", "exit 1"]);
    let brief_path = base.root.join("brief.md");
    std::fs::write(&brief_path, brief).expect("write brief");
    let claude_dir = base.root.join("claude-auth");
    std::fs::create_dir_all(&claude_dir).expect("create claude auth dir");
    let claude_auth = claude_dir.join("claude.json");

    let missing_model = Swarm::new(&["exit 1", "exit 1"]).with(
        "roles",
        json!([
            { "name": "openai", "count": 1, "brief": brief_path },
            {
                "name": "claude",
                "count": 1,
                "brief": brief_path,
                "provider": "anthropic",
                "api_base": "https://api.anthropic.com/v1",
                "auth_file": claude_auth,
                "max_output_tokens": 16384,
            },
        ]),
    );
    assert!(
        missing_model
            .refuses("run", &[])
            .contains("switches provider to \"anthropic\" without model")
    );

    let defaulted_api_and_tokens = Swarm::new(&["exit 1", "exit 1"]).with(
        "roles",
        json!([
            { "name": "openai", "count": 1, "brief": brief_path },
            {
                "name": "claude",
                "count": 1,
                "brief": brief_path,
                "provider": "anthropic",
                "model": "claude-opus-4-6",
                "auth_file": claude_auth,
            },
        ]),
    );
    defaulted_api_and_tokens.ended("agents_ended");
    let defaulted_role_cfg: Value = serde_json::from_str(&read(
        &defaulted_api_and_tokens.run.join("agents/2/config.json"),
    ))
    .expect("claude role config");
    assert_eq!(
        defaulted_role_cfg["api_base"],
        "https://api.anthropic.com/v1"
    );
    assert_eq!(defaulted_role_cfg["max_output_tokens"], 32768);

    let missing_account_login = Swarm::new(&["exit 1", "exit 1"]).with(
        "roles",
        json!([
            { "name": "openai", "count": 1, "brief": brief_path },
            {
                "name": "claude",
                "count": 1,
                "brief": brief_path,
                "provider": "anthropic",
                "model": "claude-opus-4-6",
            },
        ]),
    );
    let missing_acc_err = missing_account_login.refuses("run", &[]);
    assert!(
        missing_acc_err.contains("account \"anthropic\" has no login file")
            && missing_acc_err.contains("smenos auth login anthropic"),
        "{missing_acc_err}"
    );

    let top_anthropic_with_auth_base = Swarm::new(&["exit 1"])
        .with("provider", json!("anthropic"))
        .with("max_output_tokens", json!(16384))
        .with("auth_base", json!("https://example.invalid"));
    assert!(
        top_anthropic_with_auth_base
            .refuses("run", &[])
            .contains("auth_base is only used with provider \"openai-responses\"")
    );

    let top_anthropic_default_max = Swarm::new(&["exit 1"]).with("provider", json!("anthropic"));
    top_anthropic_default_max.ended("agents_ended");
    let top_anth_cfg: Value = serde_json::from_str(&read(
        &top_anthropic_default_max.run.join("agents/1/config.json"),
    ))
    .expect("top anthropic config");
    assert_eq!(top_anth_cfg["max_output_tokens"], 32768);

    let missing_auth_dir = Swarm::new(&["exit 1", "exit 1"]).with(
        "roles",
        json!([
            { "name": "openai", "count": 1, "brief": brief_path },
            {
                "name": "claude",
                "count": 1,
                "brief": brief_path,
                "provider": "anthropic",
                "model": "claude-opus-5-5",
                "api_base": "https://api.anthropic.com/v1",
                "auth_file": base.root.join("nonexistent-auth-dir/claude.json"),
                "max_output_tokens": 16384,
            },
        ]),
    );
    assert!(
        missing_auth_dir
            .refuses("run", &[])
            .contains("is not in an existing directory")
    );

    let root_auth = Swarm::new(&["exit 1"])
        .with("sandbox", json!("bwrap"))
        .with("auth_file", json!("/auth.json"));
    assert!(root_auth.refuses("run", &[]).contains("directly in /"));

    let traversal_auth = Swarm::new(&["exit 1"])
        .with("sandbox", json!("bwrap"))
        .with(
            "auth_file",
            json!(format!("{}/../etc/auth.json", claude_dir.display())),
        );
    assert!(traversal_auth.refuses("run", &[]).contains("contains '..'"));

    let trailing_slash = Swarm::new(&["exit 1"])
        .with("sandbox", json!("bwrap"))
        .with("auth_file", json!(format!("{}/", claude_dir.display())));
    assert!(
        trailing_slash
            .refuses("run", &[])
            .contains("names a directory")
    );

    let overlap_run = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    let overlap_path = overlap_run.run.join("auth.json");
    let overlap_run = overlap_run.with("auth_file", json!(overlap_path));
    assert!(
        overlap_run
            .refuses("run", &[])
            .contains("overlaps the run directory")
    );

    let escaping_symlink_swarm = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    let outside = escaping_symlink_swarm.root.join("outside.json");
    std::fs::write(&outside, "{}").expect("write outside");
    let link_dir = escaping_symlink_swarm.root.join("link-auth");
    std::fs::create_dir_all(&link_dir).expect("create link dir");
    let link_auth = link_dir.join("claude.json");
    std::os::unix::fs::symlink(&outside, &link_auth).expect("symlink outside");
    let escaping_symlink_swarm = escaping_symlink_swarm.with("auth_file", json!(link_auth));
    assert!(
        escaping_symlink_swarm
            .refuses("run", &[])
            .contains("symlink outside its directory")
    );

    let system_auth = Swarm::new(&["exit 1"])
        .with("sandbox", json!("bwrap"))
        .with("auth_file", json!("/etc/hosts"));
    assert!(
        system_auth
            .refuses("run", &[])
            .contains("inside /tmp or a sandbox-mounted system directory")
    );

    let tmp_auth = Swarm::new(&["exit 1"])
        .with("sandbox", json!("bwrap"))
        .with("auth_file", json!("/tmp/auth.json"));
    assert!(
        tmp_auth
            .refuses("run", &[])
            .contains("inside /tmp or a sandbox-mounted system directory")
    );

    let pkg_auth_swarm = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    let pkg_auth_path = pkg_auth_swarm.package.join("auth.json");
    let pkg_auth_swarm = pkg_auth_swarm.with("auth_file", json!(pkg_auth_path));
    assert!(
        pkg_auth_swarm
            .refuses("run", &[])
            .contains("overlaps the package directory")
    );
}

#[test]
fn mixed_provider_roles_isolate_auth_directories_in_bwrap_and_propagate_config() {
    let swarm = Swarm::new(&[
        r#"
if [ -e "$ROOT/auth/auth.json" ] || [ -e "$ROOT/claude-auth/claude.json" ]; then
    echo leaked > leak
fi
exit 1"#,
        r#"
if [ -e "$ROOT/claude-auth/claude.json" ] || [ -e "$ROOT/auth/auth.json" ]; then
    echo leaked > leak
fi
exit 1"#,
    ]);
    let b1 = swarm.root.join("b1.md");
    let b2 = swarm.root.join("b2.md");
    std::fs::write(&b1, "OpenAI builder.\n").expect("b1");
    std::fs::write(&b2, "Claude breaker.\n").expect("b2");
    std::fs::write(swarm.root.join("auth/auth.json"), r#"{"secret":"openai"}"#)
        .expect("write openai auth");
    let claude_dir = swarm.root.join("claude-auth");
    std::fs::create_dir_all(&claude_dir).expect("create claude dir");
    let claude_auth = claude_dir.join("claude.json");
    std::fs::write(&claude_auth, r#"{"api_key":"sk-ant-api03-secret"}"#)
        .expect("write claude auth");

    let swarm = swarm
        .with("sandbox", json!("bwrap"))
        .with("auth_base", json!("http://openai-auth.invalid"))
        .with(
            "roles",
            json!([
                { "name": "builder", "count": 1, "brief": b1 },
                {
                    "name": "breaker",
                    "count": 1,
                    "brief": b2,
                    "provider": "anthropic",
                    "model": "claude-opus-5-5",
                    "reasoning_effort": "max",
                    "api_base": "https://api.anthropic.com/v1",
                    "auth_file": claude_auth,
                    "max_output_tokens": 16384,
                },
            ]),
        );

    swarm.ended("agents_ended");

    assert!(!swarm.work(1, "leak").exists());
    assert!(!swarm.work(2, "leak").exists());

    let cfg1: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/config.json"))).expect("cfg1");
    assert_eq!(cfg1.get("provider"), None);
    assert_eq!(cfg1["api_base"], "http://model.invalid");
    assert_eq!(cfg1.get("auth_base"), None);
    assert_eq!(cfg1.get("auth_file"), None);
    assert_eq!(cfg1["proxy_socket"], "/run/smenos-proxy.sock");
    assert_eq!(cfg1.get("max_output_tokens"), None);

    let cfg2: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/2/config.json"))).expect("cfg2");
    assert_eq!(cfg2["provider"], "anthropic");
    assert_eq!(cfg2["model"], "claude-opus-5-5");
    assert_eq!(cfg2["reasoning_effort"], "max");
    assert_eq!(cfg2["api_base"], "https://api.anthropic.com/v1");
    assert_eq!(cfg2.get("auth_base"), None);
    assert_eq!(cfg2.get("auth_file"), None);
    assert_eq!(cfg2["proxy_socket"], "/run/smenos-proxy.sock");
    assert_eq!(cfg2["max_output_tokens"], 16384);
}

#[test]
fn continue_refuses_changing_a_kept_agents_provider_until_replaced() {
    let swarm = Swarm::new(&["exit 1"]);
    let claude_dir = swarm.root.join("claude-auth");
    std::fs::create_dir_all(&claude_dir).expect("create claude dir");
    let claude_auth = claude_dir.join("claude.json");
    std::fs::write(&claude_auth, r#"{"api_key":"sk-ant-api03-secret"}"#)
        .expect("write claude auth");

    swarm.ended("agents_ended");

    let swarm = swarm
        .with("provider", json!("anthropic"))
        .with("api_base", json!("https://api.anthropic.com/v1"))
        .with("auth_file", json!(claude_auth))
        .with("max_output_tokens", json!(16384));

    assert!(
        swarm
            .refuses("continue", &[])
            .contains("agent 1 ran with provider \"openai-responses\" and is now \"anthropic\"")
    );

    std::fs::create_dir_all(swarm.run.join("agents/1/state")).expect("create state dir");
    std::fs::write(
        swarm.run.join("agents/1/state/state.json"),
        r#"{"provider":"openai-responses"}"#,
    )
    .expect("write state");
    std::fs::remove_file(swarm.run.join("agents/1/config.json")).expect("remove agent config");
    assert!(
        swarm
            .refuses("continue", &[])
            .contains("agent 1 ran with provider \"openai-responses\" and is now \"anthropic\"")
    );

    swarm.replace(1);
    swarm.continued("agents_ended");

    let cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/config.json"))).expect("cfg");
    assert_eq!(cfg["provider"], "anthropic");
    assert_eq!(cfg["max_output_tokens"], 16384);
}

#[test]
fn rapid_exit_zero_backs_off_exponentially_and_wakes_immediately_on_inbox() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
count=$(wc -l < starts)
case "$count" in
1)
    exit 0
    ;;
2)
    cat "$session"/inbox/*-continue.md > continue_2
    rm -f "$session"/inbox/*.md
    exit 0
    ;;
3)
    cat "$session"/inbox/*-continue.md > continue_3
    rm -f "$session"/inbox/*.md
    echo "hold wake 1" > answer
    submit answer > /dev/null
    exit 0
    ;;
4)
    cat "$session"/inbox/*-continue.md > continue_4
    ls "$session"/inbox > inbox_4
    rm -f "$session"/inbox/*.md
    touch "$ROOT/agent1_woken"
    exit 0
    ;;
*)
    exit 1
    ;;
esac
"#])
    .with("continue_wait_seconds", json!(1));

    let child = swarm.spawn();
    wait_for("agent 1 third backoff exit", || {
        swarm.package.join("started-wake").exists()
            && swarm
                .events_named("agent_exit")
                .iter()
                .filter(|event| event["agent"] == 1 && event["exit"] == 0)
                .count()
                >= 3
    });
    let before_wake = Instant::now();
    std::fs::write(swarm.package.join("open-wake"), "").expect("release wake judge");
    wait_for("agent 1 woken by inbox", || {
        swarm.root.join("agent1_woken").exists()
    });
    let wake_elapsed = before_wake.elapsed();
    assert!(
        wake_elapsed < Duration::from_secs(3),
        "expected immediate inbox wake well before 4s backoff, took {wake_elapsed:?}"
    );

    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");

    let agent1_exits: Vec<Value> = swarm
        .events_named("agent_exit")
        .into_iter()
        .filter(|event| event["agent"] == 1)
        .collect();
    assert_eq!(agent1_exits.len(), 5, "{agent1_exits:?}");
    assert_eq!(agent1_exits[0]["then"], "continue");
    assert_eq!(agent1_exits[0]["wait_seconds"], 1);
    assert_eq!(agent1_exits[1]["then"], "continue");
    assert_eq!(agent1_exits[1]["wait_seconds"], 2);
    assert_eq!(agent1_exits[2]["then"], "continue");
    assert_eq!(agent1_exits[2]["wait_seconds"], 4);
    assert_eq!(agent1_exits[3]["then"], "continue");
    assert_eq!(agent1_exits[3]["wait_seconds"], 1);
    assert_eq!(agent1_exits[4]["then"], "ended");

    let expected_backoff_msg = "The run continues. Do not end your turn just to wait, poll, or reset context (ending a turn does not reset $SMENOS_SESSION/transcript.json); pick concrete work consistent with your role and work in work/.\n";
    assert_eq!(read(&swarm.work(1, "continue_2")), expected_backoff_msg);
    assert_eq!(read(&swarm.work(1, "continue_3")), expected_backoff_msg);
    assert_eq!(read(&swarm.work(1, "continue_4")), "The run continues.\n");

    let mut finish_while_waiting = Swarm::new(&["echo start >> starts\nexit 0"])
        .with("minutes", json!(0.06))
        .with("continue_minutes_min", json!(0.02));
    finish_while_waiting
        .config
        .as_object_mut()
        .expect("config object")
        .remove("continue_wait_seconds");
    finish_while_waiting.ended("agents_finished");
    assert_eq!(
        finish_while_waiting.events_named("agent_start").len(),
        1,
        "agent must transition to finished instead of respawning after continue_minutes_min"
    );
    let default_exits = finish_while_waiting.events_named("agent_exit");
    assert_eq!(default_exits.len(), 1, "{default_exits:?}");
    assert_eq!(default_exits[0]["then"], "continue");
    assert_eq!(default_exits[0]["wait_seconds"], 10);
    let finished_events = finish_while_waiting.events_named("agent_finished");
    assert_eq!(finished_events.len(), 1, "{finished_events:?}");
    assert_eq!(finished_events[0]["agent"], 1);
    let finish_status = finish_while_waiting.status();
    assert!(
        finish_status.ends_with("1\t-\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{finish_status}"
    );

    let time_while_waiting = Swarm::new(&["echo start >> starts\nexit 0"])
        .with("minutes", json!(0.02))
        .with("continue_minutes_min", json!(0))
        .with("continue_wait_seconds", json!(u64::MAX));
    time_while_waiting.ended("time");
    assert_eq!(
        time_while_waiting.events_named("agent_start").len(),
        1,
        "agent waiting on backoff at deadline must not respawn"
    );
    assert!(
        time_while_waiting.events_named("agent_finished").is_empty(),
        "run ending by time must not emit agent_finished"
    );
    let time_status = time_while_waiting.status();
    assert!(
        time_status.starts_with("run\tended: time\n"),
        "{time_status}"
    );
    assert!(
        time_status.ends_with("1\t-\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{time_status}"
    );
}

#[test]
fn status_reports_agent_idle_and_stall_visibility() {
    let swarm = Swarm::new(&[
        "exit 0",
        r#"
now=$(date +%s)
printf '{"event":"tool","at":%s,"command":"ls","exit":0,"killed":false,"seconds":0}\n' "$now" >> "$session/journal.jsonl"
touch "$ROOT/agent2_ready"
idle
"#,
    ])
    .with("minutes", json!(1.0))
    .with("continue_minutes_min", json!(2.0))
    .with("bash_timeout_seconds_max", json!(60))
    .with("model_call_seconds_max", json!(120));

    let mut child = swarm.spawn();
    wait_for("agent 1 finished and agent 2 ready", || {
        swarm.root.join("agent2_ready").exists()
            && swarm
                .events_named("agent_exit")
                .iter()
                .any(|event| event["agent"] == 1 && event["then"] == "finished")
    });

    let live_status = swarm.status();
    assert!(
        live_status.contains(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\t-\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n\
             2\t-\trunning\t1\t$0.00\t0\t0\t-\t0m\t-\n"
        ),
        "{live_status}"
    );

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let ended_status = swarm.status();
    assert!(
        ended_status.ends_with(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\t-\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n\
             2\t-\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{ended_status}"
    );

    let stalled = Swarm::new(&["exit 1", "exit 1", "exit 1"])
        .with("bash_timeout_seconds_max", json!(60))
        .with("model_call_seconds_max", json!(120));
    stalled.ended("agents_ended");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs();
    let stalled_epochs = json!([
        {
            "agent": 1,
            "model": "model-under-test",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        },
        {
            "agent": 2,
            "model": "model-under-test",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        },
        {
            "agent": 3,
            "model": "model-under-test",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        },
    ]);
    let journal = [
        json!({
            "event": "start",
            "at": now - 600,
            "ends_at": now + 600,
            "agents": 3,
            "sharing": "folder",
            "sandbox": "none",
            "agent_epochs": stalled_epochs,
        }),
        json!({ "event": "agent_start", "at": now - 600, "agent": 1, "start": 1 }),
        json!({ "event": "agent_start", "at": now - 600, "agent": 2, "start": 1 }),
        json!({ "event": "agent_start", "at": now - 240, "agent": 3, "start": 1 }),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(stalled.run.join("journal.jsonl"), format!("{journal}\n"))
        .expect("write journal");
    std::fs::write(
        stalled.run.join("agents/1/journal.jsonl"),
        format!(
            "{}\n",
            json!({ "event": "tool", "at": now - 300, "command": "sleep", "exit": 0 })
        ),
    )
    .expect("write agent 1 journal");
    std::fs::write(
        stalled.run.join("agents/2/journal.jsonl"),
        format!(
            "{}\n",
            json!({ "event": "model", "at": now - 120, "input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0 })
        ),
    )
    .expect("write agent 2 journal");
    let _ = std::fs::remove_file(stalled.run.join("agents/3/journal.jsonl"));

    let _stalled_lock = std::fs::File::open(&stalled.run).expect("open stalled run");
    _stalled_lock
        .try_lock()
        .expect("lock stalled run as live supervisor");
    let stalled_status = stalled.status();
    assert!(
        stalled_status.ends_with(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\t-\trunning\t1\t$0.00\t0\t0\t-\t5m (stalled)\t-\n\
             2\t-\trunning\t1\t$0.00\t0\t0\t-\t2m\t-\n\
             3\t-\trunning\t1\t$0.00\t0\t0\t-\t4m (stalled)\t-\n"
        ),
        "{stalled_status}"
    );

    let continued_journal = format!(
        "{journal}\n{}\n{}\n{}\n",
        json!({ "event": "end", "at": now - 200, "reason": "interrupted", "spend_dollars": 0.0 }),
        json!({
            "event": "start",
            "at": now - 10,
            "ends_at": now + 600,
            "agents": 3,
            "sharing": "folder",
            "sandbox": "none",
            "agent_epochs": stalled_epochs,
        }),
        json!({ "event": "agent_start", "at": now - 10, "agent": 1, "start": 2 }),
    );
    std::fs::write(stalled.run.join("journal.jsonl"), continued_journal)
        .expect("write continued journal");

    let continued_status = stalled.status();
    drop(_stalled_lock);
    assert!(
        continued_status.contains("\n1\t-\trunning\t2\t$0.00\t0\t0\t-\t0m\t-\n"),
        "continued agent with fresh agent_start must not falsely stall on prior part journal: {continued_status}"
    );
    assert!(
        continued_status.contains("\n2\t-\trunning\t1\t$0.00\t0\t0\t-\t0m\t-\n"),
        "continued agent before agent_start must floor idle at part start rather than leaking prior part journal: {continued_status}"
    );
}

#[test]
fn collection_judge_json_and_stdout_validation() {
    for (judge, expected) in [
        (
            json!({
                "command": FRONTIER_JUDGE,
                "collection": false,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `collection`",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "collection": true,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `collection`",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "catalog", "direction": "lower" },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `direction`",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "catalog", "metrics": { "gap": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `metrics`",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).judge_json(judge);
        let error = swarm.refused();
        assert!(error.contains(expected), "{error}");
        assert!(!swarm.run.join("journal.jsonl").exists());
    }

    let swarm = Swarm::new(&[r#"
for line in \
    '{"valid":true,"measure":5,"dedup_key":"k1","notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1},"dedup_key":"k2","notes":"ok"}' \
    '{"valid":true,"notes":"ok"}' \
    '{"valid":true,"dedup_key":"","notes":"ok"}' \
    '{"valid":true,"dedup_key":"-","notes":"ok"}' \
    '{"valid":true,"dedup_key":"bad key","notes":"ok"}' \
    '{"valid":true,"dedup_key":"bad\tkey","notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"":"high"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"-":"high"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"sev=1":"high"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"severity":"very high"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"severity":"-"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"severity":"high,crit"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"auth/jwt-none","notes":"no tags"}' \
    '{"valid":true,"dedup_key":"parser/oob","tags":{"severity":"high","subsystem":"parser"},"notes":"with tags"}'
do
    printf '%s\n' "$line" > answer
    submit answer > /dev/null
done
await judged 15
exit 1"#])
    .judge_collection()
    .with("max_pending_per_agent", json!(15));
    swarm.ended("agents_ended");
    assert!(
        invalid_notes(&swarm.result("1", 1)).contains("catalog"),
        "{}",
        invalid_notes(&swarm.result("1", 1))
    );
    assert!(
        invalid_notes(&swarm.result("1", 2)).contains("catalog"),
        "{}",
        invalid_notes(&swarm.result("1", 2))
    );
    assert!(
        invalid_notes(&swarm.result("1", 3)).contains("dedup_key"),
        "{}",
        invalid_notes(&swarm.result("1", 3))
    );
    for number in 4..=13 {
        let result = swarm.result("1", number);
        assert_eq!(result["verdict"], "invalid", "result {number}: {result}");
        assert!(result.get("dedup_key").is_none(), "{result}");
        assert!(result.get("tags").is_none(), "{result}");
    }
    let r14 = swarm.result("1", 14);
    assert_eq!(r14["verdict"], "valid");
    assert_eq!(r14["dedup_key"], "auth/jwt-none");
    assert!(r14.get("tags").is_none(), "{r14}");
    assert_eq!(r14["notes"], "no tags");

    let r15 = swarm.result("1", 15);
    assert_eq!(r15["verdict"], "valid");
    assert_eq!(r15["dedup_key"], "parser/oob");
    assert_eq!(
        r15["tags"],
        json!({ "severity": "high", "subsystem": "parser" })
    );
    assert_eq!(r15["notes"], "with tags");

    let single = Swarm::new(&[r#"
for line in \
    '{"valid":true,"measure":5,"dedup_key":"k1","notes":"ok"}' \
    '{"valid":true,"measure":5,"tags":{"severity":"high"},"notes":"ok"}'
do
    printf '%s\n' "$line" > answer
    submit answer > /dev/null
done
await judged 2
exit 1"#])
    .judge_json(json!({
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "single-direction",
            "direction": "lower",
        },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .with("max_pending_per_agent", json!(3));
    single.ended("agents_ended");
    assert_eq!(single.result("1", 1)["verdict"], "invalid");
    assert_eq!(single.result("1", 2)["verdict"], "invalid");

    let frontier = Swarm::new(&[r#"
for line in \
    '{"valid":true,"metrics":{"gap":1},"dedup_key":"k1","notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1},"tags":{"severity":"high"},"notes":"ok"}'
do
    printf '%s\n' "$line" > answer
    submit answer > /dev/null
done
await judged 2
exit 1"#])
    .judge_metrics(json!({ "gap": "lower" }))
    .with("max_pending_per_agent", json!(2));
    frontier.ended("agents_ended");
    assert_eq!(frontier.result("1", 1)["verdict"], "invalid");
    assert_eq!(frontier.result("1", 2)["verdict"], "invalid");
}

#[test]
fn collection_accumulation_dedup_superseding_withdrawal_news_and_status() {
    let swarm = Swarm::new(&[
        r#"
printf '%s\n' '{"valid":true,"dedup_key":"auth/jwt-none","tags":{"severity":"high","subsystem":"auth"},"notes":"initial poc"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict1
touch $ROOT/s1-done
await test -e $ROOT/s3-done
cp "$SMENOS_RUN/catalog/catalog.json" catalog_after_2.json
printf '%s\n' '{"valid":true,"dedup_key":"auth/jwt-none","tags":{"severity":"critical","subsystem":"auth"},"withdraws":[1],"notes":"unauth poc"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict4
w1() { ls "$session"/inbox/*-withdrawn-1.md; }
await w1
cat "$session"/inbox/*-withdrawn-1.md > withdrawn1
touch $ROOT/s4-done
await test -e $ROOT/s5-done
printf '%s\n' '{"valid":false,"withdraws":[2],"notes":"parser oom not reachable"}' > answer
submit answer > /dev/null
await judged 3
printf '%s\n' '{"valid":true,"dedup_key":"parser/oom","tags":{"severity":"low","subsystem":"parser"},"notes":"reachable via header"}' > answer
submit answer > /dev/null
await judged 4
results > listing
touch $ROOT/one-done
exit 1"#,
        r#"
await test -e $ROOT/s1-done
cp "$SMENOS_RUN/catalog/catalog.json" catalog_after_1.json
printf '%s\n' '{"valid":true,"dedup_key":"parser/oom","tags":{"severity":"medium","subsystem":"parser"},"notes":"parser poc"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict2
printf '%s\n' '{"valid":true,"dedup_key":"auth/jwt-none","tags":{"severity":"high"},"notes":"duplicate poc"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict3
touch $ROOT/s3-done
await test -e $ROOT/s4-done
printf '%s\n' '{"valid":true,"dedup_key":"auth/jwt-none","withdraws":[2],"notes":"collides with 4 and must not withdraw 2"}' > answer
submit answer > /dev/null
v3() { ls "$session"/inbox/*-result-3.md; }
await v3
cat "$session"/inbox/*-result-3.md > verdict5
touch $ROOT/s5-done
await test -e $ROOT/one-done
cp "$SMENOS_RUN/catalog/catalog.json" catalog_final.json
results > listing_two
exit 1"#,
    ])
    .judge_collection();
    swarm.ended("agents_ended");
    assert!(!swarm.run.join("record").exists());

    assert_eq!(swarm.result("1", 1)["verdict"], "withdrawn");
    assert_eq!(swarm.result("1", 1)["withdrawn_by"], 4);
    assert_eq!(swarm.result("1", 1)["dedup_key"], "auth/jwt-none");
    assert_eq!(swarm.result("2", 2)["verdict"], "withdrawn");
    assert_eq!(swarm.result("2", 2)["withdrawn_by"], 6);
    let r3 = swarm.result("2", 3);
    assert_eq!(r3["verdict"], "invalid");
    let dup3 = invalid_notes(&r3);
    assert!(dup3.contains("duplicate") && dup3.contains("R-1"), "{dup3}");
    assert_eq!(swarm.result("1", 4)["verdict"], "valid");
    assert_eq!(swarm.result("1", 4)["dedup_key"], "auth/jwt-none");
    let r5 = swarm.result("2", 5);
    assert_eq!(r5["verdict"], "invalid");
    let dup5 = invalid_notes(&r5);
    assert!(dup5.contains("duplicate") && dup5.contains("R-4"), "{dup5}");
    assert_eq!(swarm.result("1", 6)["verdict"], "invalid");
    assert_eq!(swarm.result("1", 7)["verdict"], "valid");
    assert_eq!(swarm.result("1", 7)["dedup_key"], "parser/oom");

    let verdict1 = read(&swarm.work(1, "verdict1"));
    assert!(
        verdict1.contains("Submission 1 is valid (finding): dedup_key auth/jwt-none, severity=high subsystem=auth."),
        "{verdict1}"
    );
    let verdict3 = read(&swarm.work(2, "verdict3"));
    assert!(
        verdict3.contains("Submission 2 is invalid") && verdict3.contains("R-1"),
        "{verdict3}"
    );
    let withdrawn1 = read(&swarm.work(1, "withdrawn1"));
    assert_eq!(withdrawn1, "Submission 1 was withdrawn by submission 2.\n");
    let cat1: Value =
        serde_json::from_str(&read(&swarm.work(2, "catalog_after_1.json"))).expect("cat1");
    assert_eq!(
        cat1,
        json!([
            {
                "id": 1,
                "dedup_key": "auth/jwt-none",
                "tags": { "severity": "high", "subsystem": "auth" }
            }
        ])
    );
    let cat2: Value =
        serde_json::from_str(&read(&swarm.work(1, "catalog_after_2.json"))).expect("cat2");
    assert_eq!(
        cat2,
        json!([
            {
                "id": 1,
                "dedup_key": "auth/jwt-none",
                "tags": { "severity": "high", "subsystem": "auth" }
            },
            {
                "id": 2,
                "dedup_key": "parser/oom",
                "tags": { "severity": "medium", "subsystem": "parser" }
            }
        ])
    );

    let catalog_events: Vec<Value> = swarm
        .events()
        .into_iter()
        .filter(|event| event["event"] == "catalog")
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(
        catalog_events,
        vec![
            json!([1]),
            json!([1, 2]),
            json!([2, 4]),
            json!([4]),
            json!([4, 7]),
        ]
    );

    let listing = read(&swarm.work(1, "listing"));
    let lines: Vec<&str> = listing.lines().collect();
    assert_eq!(lines[0], "number\tverdict\tdedup_key\ttags\tnotes");
    assert_eq!(
        lines[1],
        "4\tvalid\tparser/oom\tseverity=low subsystem=parser\t\"reachable via header\""
    );
    assert_eq!(
        lines[3],
        "2\tvalid\tauth/jwt-none\tseverity=critical subsystem=auth\t\"unauth poc\""
    );
    assert_eq!(
        lines[4],
        "1\twithdrawn\tauth/jwt-none\tseverity=high subsystem=auth\t\"initial poc\""
    );
    let listing_two = read(&swarm.work(2, "listing_two"));
    let lines_two: Vec<&str> = listing_two.lines().collect();
    assert!(
        lines_two[2].starts_with("2\tinvalid (duplicate_key)\t-\t-\t"),
        "{}",
        lines_two[2]
    );

    let status = swarm.status();
    assert!(
        status.contains("findings\t2 (severity: critical=1, low=1; subsystem: auth=1, parser=1)\n"),
        "{status}"
    );
    assert!(
        status.contains(
            "finding\tresult 4, agent 1, auth/jwt-none, severity=critical subsystem=auth\n"
        ),
        "{status}"
    );
    assert!(
        status.contains("finding\tresult 7, agent 1, parser/oom, severity=low subsystem=parser\n"),
        "{status}"
    );
    assert!(
        status.contains(
            "agent\trole\tstate\tstarts\tspend\tsubmissions\tvalid\tfindings\tidle\toutput\n"
        ),
        "{status}"
    );
    assert!(
        status.contains("1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t4\t2\t2\t-\t"),
        "{status}"
    );
    assert!(
        status.contains("2\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t3\t0\t-\t-\t"),
        "{status}"
    );
    assert!(status.contains("last_move\t0m ago\n"), "{status}");
}

#[test]
fn collection_concurrent_duplicate_accepts_only_one() {
    let swarm = Swarm::new(&[r#"
printf '%s\n' 'hold 1 {"valid":true,"dedup_key":"race/key","tags":{"severity":"high"},"notes":"first"}' > answer
submit answer > /dev/null
printf '%s\n' 'hold 2 {"valid":true,"dedup_key":"race/key","tags":{"severity":"high"},"notes":"second"}' > answer
submit answer > /dev/null
exit 1"#])
    .judge_collection()
    .with("judge_concurrency", json!(2));
    let child = swarm.spawn();
    wait_for("both judges started", || {
        swarm.package.join("started-1").exists() && swarm.package.join("started-2").exists()
    });
    std::fs::write(swarm.package.join("open-1"), "").expect("open judge 1");
    std::fs::write(swarm.package.join("open-2"), "").expect("open judge 2");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let r1 = swarm.result("1", 1);
    let r2 = swarm.result("1", 2);
    let valid_count = [&r1, &r2]
        .iter()
        .filter(|result| result["verdict"] == "valid")
        .count();
    assert_eq!(valid_count, 1, "r1={r1}, r2={r2}");
    let (winner, loser) = if r1["verdict"] == "valid" {
        (1_u64, &r2)
    } else {
        (2_u64, &r1)
    };
    assert_eq!(loser["verdict"], "invalid");
    let notes = invalid_notes(loser);
    assert!(
        notes.contains("duplicate") && notes.contains(&format!("R-{winner}")),
        "{notes}"
    );
}

#[test]
fn collection_withdrawing_last_finding_emits_empty_news_and_status_none() {
    let swarm = Swarm::new(&[
        r#"
printf '%s\n' '{"valid":true,"dedup_key":"only/bug","tags":{"severity":"high"},"notes":"poc"}' > answer
submit answer > /dev/null
await judged 1
touch $ROOT/s1-done
await test -e $ROOT/s2-done
cp "$SMENOS_RUN/catalog/catalog.json" empty_catalog.json
ls "$SMENOS_RUN/catalog" | sort > empty_entries
exit 1"#,
        r#"
await test -e $ROOT/s1-done
printf '%s\n' '{"valid":false,"withdraws":[1],"notes":"false positive"}' > answer
submit answer > /dev/null
await judged 1
touch $ROOT/s2-done
exit 1"#,
    ])
    .judge_collection();
    swarm.ended("agents_ended");

    let empty_catalog: Value =
        serde_json::from_str(&read(&swarm.work(1, "empty_catalog.json"))).expect("empty catalog");
    assert_eq!(empty_catalog, json!([]));
    assert_eq!(read(&swarm.work(1, "empty_entries")), "catalog.json\n");
    let status = swarm.status();
    assert!(status.contains("findings\tnone\n"), "{status}");
    let catalog_events: Vec<Value> = swarm
        .events()
        .into_iter()
        .filter(|event| event["event"] == "catalog")
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(catalog_events, vec![json!([1]), json!([])]);
}

#[test]
fn collection_sharing_none_isolates_dedup_across_agents_and_dedups_globally() {
    let swarm = Swarm::new(&[
        r#"
printf '%s\n' '{"valid":true,"dedup_key":"shared/bug","tags":{"severity":"high"},"notes":"agent 1"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict1
exit 1"#,
        r#"
await test -e "$PACKAGE/a1-done"
printf '%s\n' '{"valid":true,"dedup_key":"shared/bug","tags":{"severity":"high"},"notes":"agent 2"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict2
printf '%s\n' '{"valid":true,"dedup_key":"shared/bug","notes":"agent 2 own dup"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict3
results > listing
exit 1"#,
    ])
    .judge_collection()
    .with("isolated", json!(true))
    .with("sandbox", json!("bwrap"));
    let child = swarm.spawn();
    wait_for("agent 1 result 1 judged", || {
        swarm.run.join("results/1/1.json").exists()
    });
    std::fs::write(swarm.package.join("a1-done"), "").expect("release agent 2");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("2", 2)["verdict"], "valid");
    let r3 = swarm.result("2", 3);
    assert_eq!(r3["verdict"], "invalid");
    let dup3 = invalid_notes(&r3);
    assert!(dup3.contains("duplicate") && dup3.contains("R-2"), "{dup3}");
    assert!(!dup3.contains("R-1"), "{dup3}");

    let verdict2 = read(&swarm.work(2, "verdict2"));
    assert!(
        verdict2.contains("Submission 1 is valid (finding): dedup_key shared/bug"),
        "{verdict2}"
    );
    let listing = read(&swarm.work(2, "listing"));
    assert!(!listing.contains("agent 1"), "{listing}");
    assert!(listing.contains("1\tvalid\tshared/bug\t"), "{listing}");

    let status = swarm.status();
    assert!(
        status.contains("findings\t1 (severity: high=1)\n"),
        "{status}"
    );
    assert!(
        status.contains("finding\tresult 1, agent 1, shared/bug, severity=high\n"),
        "{status}"
    );
    assert!(!status.contains("finding\tresult 2,"), "{status}");
    assert!(
        status.contains("1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t1\t1\t1\t-\t"),
        "{status}"
    );
    assert!(
        status.contains("2\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t2\t1\t-\t-\t"),
        "{status}"
    );
}

#[test]
fn collection_objective_mismatch_returns_typed_error_instead_of_panicking() {
    let swarm = Swarm::new(&[r#"
printf '%s\n' '{"valid":true,"dedup_key":"k1","notes":"ok"}' > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .judge_collection();
    swarm.ended("agents_ended");

    std::fs::write(
        swarm.package.join("judge.json"),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": {
                "kind": "single-direction",
                "direction": "higher",
            },
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": 67108864,
        })
        .to_string(),
    )
    .expect("rewrite judge.json to single-direction");

    let continue_err = swarm.refuses("continue", &[]);
    assert!(
        continue_err.contains("does not match this package's single-direction objective"),
        "{continue_err}"
    );
    let status_err = swarm.refuses("status", &[]);
    assert!(
        status_err.contains("does not match this package's single-direction objective"),
        "{status_err}"
    );

    let single = Swarm::new(&[r#"
echo 5 > answer
submit answer > /dev/null
await judged 1
exit 1"#]);
    single.ended("agents_ended");
    std::fs::write(
        single.package.join("judge.json"),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": { "kind": "catalog" },
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": 67108864,
        })
        .to_string(),
    )
    .expect("rewrite judge.json to catalog");
    let single_continue_err = single.refuses("continue", &[]);
    assert!(
        single_continue_err.contains("does not match this package's catalog objective"),
        "{single_continue_err}"
    );
    let single_status_err = single.refuses("status", &[]);
    assert!(
        single_status_err.contains("does not match this package's catalog objective"),
        "{single_status_err}"
    );
}

#[test]
fn openrouter_provider_config_validation_mixed_bwrap_and_continue_refusal() {
    let brief = "Work carefully.\n";
    let base = Swarm::new(&["exit 1", "exit 1"]);
    let brief_path = base.root.join("brief.md");
    std::fs::write(&brief_path, brief).expect("write brief");
    let or_dir = base.root.join("openrouter-auth");
    std::fs::create_dir_all(&or_dir).expect("create openrouter auth dir");
    let or_auth = or_dir.join("openrouter.json");

    let top_with_auth_base = Swarm::new(&["exit 1"])
        .with("provider", json!("openrouter"))
        .with("api_base", json!("https://openrouter.ai/api/v1"))
        .with("auth_file", json!(&or_auth))
        .with("auth_base", json!("https://example.invalid"));
    assert!(
        top_with_auth_base
            .refuses("run", &[])
            .contains("auth_base is only used with provider \"openai-responses\"")
    );

    let top_with_auth_base_and_overriding_role = Swarm::new(&["exit 1"])
        .with("provider", json!("openrouter"))
        .with("api_base", json!("https://openrouter.ai/api/v1"))
        .with("auth_file", json!(&or_auth))
        .with("auth_base", json!("https://example.invalid"))
        .with(
            "roles",
            json!([{
                "name": "openai",
                "count": 1,
                "brief": brief_path,
                "provider": "openai-responses",
                "model": "gpt-5",
                "api_base": "https://api.openai.com/v1",
                "auth_file": or_auth,
            }]),
        );
    assert!(
        top_with_auth_base_and_overriding_role
            .refuses("run", &[])
            .contains("auth_base is only used with provider \"openai-responses\"")
    );

    let role_with_auth_base = Swarm::new(&["exit 1", "exit 1"]).with(
        "roles",
        json!([
            { "name": "openai", "count": 1, "brief": brief_path },
            {
                "name": "openrouter",
                "count": 1,
                "brief": brief_path,
                "provider": "openrouter",
                "model": "deepseek/deepseek-r1",
                "api_base": "https://openrouter.ai/api/v1",
                "auth_file": or_auth,
                "auth_base": "https://example.invalid",
            },
        ]),
    );
    assert!(
        role_with_auth_base
            .refuses("run", &[])
            .contains("uses provider \"openrouter\" which does not use auth_base")
    );

    let role_missing_model = Swarm::new(&["exit 1", "exit 1"]).with(
        "roles",
        json!([
            { "name": "openai", "count": 1, "brief": brief_path },
            {
                "name": "openrouter",
                "count": 1,
                "brief": brief_path,
                "provider": "openrouter",
                "api_base": "https://openrouter.ai/api/v1",
                "auth_file": or_auth,
            },
        ]),
    );
    assert!(
        role_missing_model
            .refuses("run", &[])
            .contains("switches provider to \"openrouter\" without model")
    );

    let swarm = Swarm::new(&[
        r#"
if [ -e "$ROOT/auth/auth.json" ] || [ -e "$ROOT/claude-auth/claude.json" ] || [ -e "$ROOT/openrouter-auth/openrouter.json" ]; then
    echo leaked > leak
fi
exit 1"#,
        r#"
if [ -e "$ROOT/claude-auth/claude.json" ] || [ -e "$ROOT/auth/auth.json" ] || [ -e "$ROOT/openrouter-auth/openrouter.json" ]; then
    echo leaked > leak
fi
exit 1"#,
        r#"
if [ -e "$ROOT/openrouter-auth/openrouter.json" ] || [ -e "$ROOT/auth/auth.json" ] || [ -e "$ROOT/claude-auth/claude.json" ]; then
    echo leaked > leak
fi
exit 1"#,
    ]);
    let b1 = swarm.root.join("b1.md");
    let b2 = swarm.root.join("b2.md");
    let b3 = swarm.root.join("b3.md");
    std::fs::write(&b1, "OpenAI builder.\n").expect("b1");
    std::fs::write(&b2, "Claude breaker.\n").expect("b2");
    std::fs::write(&b3, "OpenRouter explorer.\n").expect("b3");
    std::fs::write(swarm.root.join("auth/auth.json"), r#"{"secret":"openai"}"#)
        .expect("write openai auth");
    let claude_dir = swarm.root.join("claude-auth");
    std::fs::create_dir_all(&claude_dir).expect("create claude dir");
    let claude_auth = claude_dir.join("claude.json");
    std::fs::write(&claude_auth, r#"{"api_key":"sk-ant-api03-secret"}"#)
        .expect("write claude auth");
    let openrouter_dir = swarm.root.join("openrouter-auth");
    std::fs::create_dir_all(&openrouter_dir).expect("create openrouter dir");
    let openrouter_auth = openrouter_dir.join("openrouter.json");
    std::fs::write(&openrouter_auth, r#"{"api_key":"sk-or-v1-secret"}"#)
        .expect("write openrouter auth");

    let swarm = swarm
        .with("agents", json!(3))
        .with("sandbox", json!("bwrap"))
        .with("auth_base", json!("http://openai-auth.invalid"))
        .with(
            "roles",
            json!([
                { "name": "builder", "count": 1, "brief": b1 },
                {
                    "name": "breaker",
                    "count": 1,
                    "brief": b2,
                    "provider": "anthropic",
                    "model": "claude-opus-5-5",
                    "reasoning_effort": "max",
                    "api_base": "https://api.anthropic.com/v1",
                    "auth_file": claude_auth,
                    "max_output_tokens": 16384,
                },
                {
                    "name": "explorer",
                    "count": 1,
                    "brief": b3,
                    "provider": "openrouter",
                    "model": "deepseek/deepseek-v1.4-flash-1017",
                    "reasoning_effort": "high",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_file": openrouter_auth,
                },
            ]),
        );

    swarm.ended("agents_ended");

    assert!(!swarm.work(1, "leak").exists());
    assert!(!swarm.work(2, "leak").exists());
    assert!(!swarm.work(3, "leak").exists());

    let cfg3: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/3/config.json"))).expect("cfg3");
    assert_eq!(cfg3["provider"], "openrouter");
    assert_eq!(cfg3["model"], "deepseek/deepseek-v1.4-flash-1017");
    assert_eq!(cfg3["reasoning_effort"], "high");
    assert_eq!(cfg3["api_base"], "https://openrouter.ai/api/v1");
    assert_eq!(cfg3.get("auth_base"), None);
    assert_eq!(cfg3.get("auth_file"), None);
    assert_eq!(cfg3["proxy_socket"], "/run/smenos-proxy.sock");
    assert_eq!(cfg3.get("max_output_tokens"), None);

    let cont = Swarm::new(&["exit 1"]);
    let cont_or_dir = cont.root.join("openrouter-auth");
    std::fs::create_dir_all(&cont_or_dir).expect("create dir");
    let cont_or_auth = cont_or_dir.join("openrouter.json");
    std::fs::write(&cont_or_auth, r#"{"api_key":"sk-or-v1-secret"}"#).expect("write auth");
    cont.ended("agents_ended");

    let cont = cont
        .with("provider", json!("openrouter"))
        .with("model", json!("deepseek/deepseek-v1.4-flash-1017"))
        .with("api_base", json!("https://openrouter.ai/api/v1"))
        .with("auth_file", json!(cont_or_auth));
    assert!(
        cont.refuses("continue", &[])
            .contains("agent 1 ran with provider \"openai-responses\" and is now \"openrouter\"")
    );

    cont.replace(1);
    cont.continued("agents_ended");
    let cfg: Value =
        serde_json::from_str(&read(&cont.run.join("agents/1/config.json"))).expect("cfg");
    assert_eq!(cfg["provider"], "openrouter");
    assert_eq!(cfg.get("max_output_tokens"), None);
}

struct RecordedRequest {
    line: String,
    headers: std::collections::BTreeMap<String, String>,
    body: String,
}

struct MockHttpServer {
    port: u16,
    connections: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    requests: std::sync::Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
}

enum MockResponse {
    Sse(&'static str),
    Json(String),
    Redirect(String),
}

impl MockHttpServer {
    fn start(label: &'static str, stream_sse: bool) -> Self {
        let mode = if stream_sse {
            MockResponse::Sse(label)
        } else {
            MockResponse::Json(format!("{{\"server\":\"{label}\"}}"))
        };
        Self::start_with(mode)
    }

    fn start_json(payload: String) -> Self {
        Self::start_with(MockResponse::Json(payload))
    }

    fn start_redirect(location: String) -> Self {
        Self::start_with(MockResponse::Redirect(location))
    }

    fn start_with(mode: MockResponse) -> Self {
        use std::collections::BTreeMap;
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex, atomic::AtomicUsize};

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
                    let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                        return;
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
                        return;
                    }
                    seen.lock().expect("lock requests").push(RecordedRequest {
                        line: request_line.trim().to_owned(),
                        headers,
                        body: String::from_utf8_lossy(&body).into_owned(),
                    });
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
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                                payload.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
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

    fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<(String, String, Option<String>)> {
        self.requests
            .lock()
            .expect("lock requests")
            .iter()
            .map(|r| {
                (
                    r.line.clone(),
                    r.body.clone(),
                    r.headers.get("authorization").cloned(),
                )
            })
            .collect()
    }

    fn raw_requests(&self) -> Vec<(String, std::collections::BTreeMap<String, String>, String)> {
        self.requests
            .lock()
            .expect("lock requests")
            .iter()
            .map(|r| (r.line.clone(), r.headers.clone(), r.body.clone()))
            .collect()
    }
}

#[test]
fn under_bwrap_network_is_isolated_and_proxy_enforces_allowlist_and_cleans_up() {
    let allowed = MockHttpServer::start("allowed", true);
    let auth = MockHttpServer::start_json(
        json!({
            "access_token": "refreshed-openai-secret",
            "refresh_token": "next-refresh-token",
            "expires_in": 3600,
        })
        .to_string(),
    );
    let forbidden = MockHttpServer::start("forbidden", false);

    let agent_script = format!(
        r#"
python3 - <<'PY'
import json, socket, os

allowed_port = {allowed_port}
auth_port = {auth_port}
forbidden_port = {forbidden_port}

def try_direct(host, port):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(2.0)
    try:
        s.connect((host, port))
        s.close()
        return "connected"
    except OSError as e:
        s.close()
        return f"err:{{e.errno}}"

def test_local_loopback():
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(1)
    port = srv.getsockname()[1]
    cli = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    cli.connect(("127.0.0.1", port))
    acc, _ = srv.accept()
    cli.sendall(b"ping")
    got = acc.recv(16)
    acc.close()
    cli.close()
    srv.close()
    return got.decode()

def unix_raw(payload):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    try:
        s.sendall(payload)
    except OSError:
        pass
    chunks = []
    while True:
        try:
            data = s.recv(4096)
        except ConnectionResetError:
            break
        if not data:
            break
        chunks.append(data)
    s.close()
    return b"".join(chunks).decode("utf-8", "replace")

mount_dir = ""
with open("/proc/self/mountinfo") as f:
    for line in f:
        parts = line.split()
        if len(parts) >= 5 and parts[4] == "/run/smenos-proxy.sock":
            mount_dir = os.path.basename(os.path.dirname(parts[3]))
            break

auth_visible = os.path.exists(os.environ.get("ROOT", "") + "/auth/auth.json")

allowed_post = unix_raw(
    (
        "POST /responses HTTP/1.1\r\n"
        "Host: 127.0.0.1\r\n"
        "Authorization: Bearer spoofed-evil-token\r\n"
        "Cookie: evil=1\r\n"
        "session_id: sess-42\r\n"
        "Content-Type: application/json\r\n"
        "Content-Length: 14\r\n\r\n"
        '{{"mode":"rev"}}'
    ).encode()
)
wrong_path = unix_raw(
    b"POST /files HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{{}}"
)
wrong_query = unix_raw(
    b"POST /responses?x=1 HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{{}}"
)
wrong_method = unix_raw(
    b"GET /responses HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
)
absolute_url = unix_raw(
    (f"POST http://127.0.0.1:{{allowed_port}}/v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n" + "{{}}").encode()
)
connect_allowed = unix_raw(
    f"CONNECT 127.0.0.1:{{allowed_port}} HTTP/1.1\r\nHost: 127.0.0.1:{{allowed_port}}\r\n\r\n".encode()
)
connect_auth = unix_raw(
    f"CONNECT 127.0.0.1:{{auth_port}} HTTP/1.1\r\nHost: 127.0.0.1:{{auth_port}}\r\n\r\n".encode()
)
connect_forbidden = unix_raw(
    f"CONNECT 127.0.0.1:{{forbidden_port}} HTTP/1.1\r\nHost: 127.0.0.1:{{forbidden_port}}\r\n\r\n".encode()
)
oversized_header = unix_raw(
    b"POST /responses HTTP/1.1\r\nX-Pad: " + (b"a" * 20000) + b"\r\n\r\n"
)

report = {{
    "direct_external": try_direct("1.1.1.1", 443),
    "direct_allowed": try_direct("127.0.0.1", allowed_port),
    "direct_forbidden": try_direct("127.0.0.1", forbidden_port),
    "local_loopback": test_local_loopback(),
    "mount_dir": mount_dir,
    "auth_visible": auth_visible,
    "allowed_post": allowed_post,
    "wrong_path": wrong_path,
    "wrong_query": wrong_query,
    "wrong_method": wrong_method,
    "absolute_url": absolute_url,
    "connect_allowed": connect_allowed,
    "connect_auth": connect_auth,
    "connect_forbidden": connect_forbidden,
    "oversized_header": oversized_header,
    "env_http_proxy": os.environ.get("HTTP_PROXY", ""),
    "env_https_proxy": os.environ.get("HTTPS_PROXY", ""),
}}
with open("report.json", "w") as f:
    json.dump(report, f)
PY
exit 1
"#,
        allowed_port = allowed.port,
        auth_port = auth.port,
        forbidden_port = forbidden.port,
    );

    let swarm = Swarm::new(&[&agent_script]);
    std::fs::write(
        swarm.root.join("auth/auth.json"),
        json!({
            "access_token": "expiring-openai-token",
            "refresh_token": "old-refresh-token",
            "client_id": "client-123",
            "expires_at": 1,
        })
        .to_string(),
    )
    .expect("write expiring openai auth");
    let swarm = swarm
        .with("sandbox", json!("bwrap"))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", allowed.port)),
        )
        .with(
            "auth_base",
            json!(format!("http://127.0.0.1:{}", auth.port)),
        );
    swarm.ended("agents_ended");

    let cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/config.json"))).expect("agent config");
    assert_eq!(cfg["proxy_socket"], "/run/smenos-proxy.sock");
    assert_eq!(cfg.get("auth_file"), None);
    assert_eq!(cfg.get("auth_base"), None);

    let report: Value =
        serde_json::from_str(&read(&swarm.work(1, "report.json"))).expect("report json");
    assert!(
        report["direct_external"]
            .as_str()
            .expect("str")
            .starts_with("err:"),
        "{report}"
    );
    assert!(
        report["direct_allowed"]
            .as_str()
            .expect("str")
            .starts_with("err:"),
        "{report}"
    );
    assert!(
        report["direct_forbidden"]
            .as_str()
            .expect("str")
            .starts_with("err:"),
        "{report}"
    );
    assert_eq!(report["local_loopback"], "ping");
    assert_eq!(report["auth_visible"], false);
    assert_eq!(report["env_http_proxy"], "");
    assert_eq!(report["env_https_proxy"], "");

    let allowed_post = report["allowed_post"].as_str().expect("str");
    assert!(
        allowed_post.starts_with("HTTP/1.1 200 OK"),
        "{allowed_post}"
    );
    assert!(
        allowed_post.contains(r#"data: {"server":"allowed","part":1}"#)
            && allowed_post.contains(r#"data: {"server":"allowed","part":2}"#),
        "{allowed_post}"
    );

    for field in [
        "wrong_path",
        "wrong_query",
        "wrong_method",
        "absolute_url",
        "connect_allowed",
        "connect_auth",
        "connect_forbidden",
    ] {
        assert!(
            report[field]
                .as_str()
                .expect("str")
                .starts_with("HTTP/1.1 403 Forbidden"),
            "{field}: {report}"
        );
    }
    assert!(
        report["oversized_header"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 431 "),
        "{report}"
    );

    assert_eq!(forbidden.connection_count(), 0);
    let raw = allowed.raw_requests();
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].0, "POST /v1/responses HTTP/1.1");
    assert_eq!(
        raw[0].1.get("authorization").map(String::as_str),
        Some("Bearer refreshed-openai-secret")
    );
    assert_eq!(
        raw[0].1.get("session_id").map(String::as_str),
        Some("sess-42")
    );
    assert_eq!(raw[0].1.get("cookie"), None);
    assert_eq!(raw[0].2, r#"{"mode":"rev"}"#);

    let auth_reqs = auth.requests();
    assert_eq!(auth_reqs.len(), 1);
    assert_eq!(auth_reqs[0].0, "POST /api/accounts/oauth/token HTTP/1.1");
    assert!(auth_reqs[0].1.contains("refresh_token=old-refresh-token"));

    let rotated: Value =
        serde_json::from_str(&read(&swarm.root.join("auth/auth.json"))).expect("rotated auth");
    assert_eq!(rotated["access_token"], "refreshed-openai-secret");
    assert_eq!(rotated["refresh_token"], "next-refresh-token");

    let mount_dir = report["mount_dir"].as_str().expect("mount dir");
    assert!(
        mount_dir.starts_with("smenos-proxy-"),
        "expected smenos-proxy-* host dir, got {mount_dir:?}"
    );
    assert!(
        !Path::new("/tmp").join(mount_dir).exists(),
        "proxy socket directory /tmp/{mount_dir} was not cleaned up"
    );
}

#[test]
fn under_bwrap_mixed_provider_roles_enforce_per_agent_proxy_allowlists() {
    let openai_api = MockHttpServer::start("openai-api", false);
    let anthropic_api = MockHttpServer::start("anthropic-api", false);
    let openrouter_api = MockHttpServer::start("openrouter-api", false);

    let probe = r#"
python3 - <<'PY'
import json, socket

def post_path(path):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    s.sendall(
        f"POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer spoofed-token\r\nx-api-key: spoofed-key\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}".encode()
    )
    chunks = []
    while True:
        data = s.recv(4096)
        if not data:
            break
        chunks.append(data)
    s.close()
    raw = b"".join(chunks).decode("utf-8", "replace")
    return raw.split("\r\n", 1)[0]

results = {
    "responses": post_path("/responses"),
    "messages": post_path("/messages"),
    "chat": post_path("/chat/completions"),
}
with open("probe.json", "w") as f:
    json.dump(results, f)
PY
exit 1
"#;

    let swarm = Swarm::new(&[probe, probe, probe]);
    let future_exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        + 3600;
    std::fs::write(
        swarm.root.join("auth/auth.json"),
        json!({
            "access_token": "openai-secret-1",
            "refresh_token": "rt-1",
            "client_id": "cid-1",
            "expires_at": future_exp,
        })
        .to_string(),
    )
    .expect("write openai auth");
    let claude_dir = swarm.root.join("claude-auth");
    std::fs::create_dir_all(&claude_dir).expect("create claude dir");
    let claude_auth = claude_dir.join("claude.json");
    std::fs::write(&claude_auth, r#"{"api_key":"anthropic-secret-2"}"#).expect("write claude auth");
    let or_dir = swarm.root.join("openrouter-auth");
    std::fs::create_dir_all(&or_dir).expect("create or dir");
    let or_auth = or_dir.join("openrouter.json");
    std::fs::write(&or_auth, r#"{"api_key":"openrouter-secret-3"}"#).expect("write or auth");
    let brief1 = swarm.brief("brief-openai.md", b"OpenAI role.\n");
    let brief2 = swarm.brief("brief-anthropic.md", b"Anthropic role.\n");
    let brief3 = swarm.brief("brief-openrouter.md", b"OpenRouter role.\n");

    let swarm = swarm
        .with("agents", json!(3))
        .with("sandbox", json!("bwrap"))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", openai_api.port)),
        )
        .with(
            "roles",
            json!([
                {
                    "name": "openai-role",
                    "count": 1,
                    "brief": brief1,
                },
                {
                    "name": "anthropic-role",
                    "count": 1,
                    "brief": brief2,
                    "provider": "anthropic",
                    "model": "claude-opus-5-5",
                    "api_base": format!("http://127.0.0.1:{}/v1", anthropic_api.port),
                    "auth_file": claude_auth,
                    "max_output_tokens": 4096,
                },
                {
                    "name": "openrouter-role",
                    "count": 1,
                    "brief": brief3,
                    "provider": "openrouter",
                    "model": "deepseek/deepseek-v4.1-flash-1017",
                    "api_base": format!("http://127.0.0.1:{}/api/v1", openrouter_api.port),
                    "auth_file": or_auth,
                }
            ]),
        );
    swarm.ended("agents_ended");

    let p1: Value =
        serde_json::from_str(&read(&swarm.work(1, "probe.json"))).expect("agent 1 probe");
    assert_eq!(p1["responses"], "HTTP/1.1 200 OK", "{p1}");
    assert_eq!(p1["messages"], "HTTP/1.1 403 Forbidden", "{p1}");
    assert_eq!(p1["chat"], "HTTP/1.1 403 Forbidden", "{p1}");

    let p2: Value =
        serde_json::from_str(&read(&swarm.work(2, "probe.json"))).expect("agent 2 probe");
    assert_eq!(p2["messages"], "HTTP/1.1 200 OK", "{p2}");
    assert_eq!(p2["responses"], "HTTP/1.1 403 Forbidden", "{p2}");
    assert_eq!(p2["chat"], "HTTP/1.1 403 Forbidden", "{p2}");

    let p3: Value =
        serde_json::from_str(&read(&swarm.work(3, "probe.json"))).expect("agent 3 probe");
    assert_eq!(p3["chat"], "HTTP/1.1 200 OK", "{p3}");
    assert_eq!(p3["responses"], "HTTP/1.1 403 Forbidden", "{p3}");
    assert_eq!(p3["messages"], "HTTP/1.1 403 Forbidden", "{p3}");

    assert_eq!(openai_api.requests().len(), 1);
    assert_eq!(
        openai_api.requests()[0].2.as_deref(),
        Some("Bearer openai-secret-1")
    );
    let anth_reqs = anthropic_api.raw_requests();
    assert_eq!(anth_reqs.len(), 1);
    assert_eq!(
        anth_reqs[0].1.get("x-api-key").map(String::as_str),
        Some("anthropic-secret-2")
    );
    assert!(!anth_reqs[0].1.contains_key("authorization"));
    assert_eq!(openrouter_api.requests().len(), 1);
    assert_eq!(
        openrouter_api.requests()[0].2.as_deref(),
        Some("Bearer openrouter-secret-3")
    );
}

#[test]
fn malformed_api_base_or_auth_base_or_proxy_socket_in_config_is_refused() {
    let with_proxy_socket = Swarm::new(&["exit 1"]).with("proxy_socket", json!("/run/other.sock"));
    let stderr = with_proxy_socket.refused();
    assert!(
        stderr.contains("proxy_socket is set for each agent by the supervisor; remove it"),
        "{stderr}"
    );

    for bad_url in [
        "not-a-url",
        "ftp://example.com/v1",
        "http://127.0.0.1:0/v1",
        "http://127.0.0.1:080/v1",
        "https://example.com:0443/v1",
        "http://user:pass@127.0.0.1:8080/v1",
        "http://[::1/v1",
        "https://",
        "http://host:notaport/v1",
        "http://127.0.0.1:8080/v1?x=1",
        "http://127.0.0.1:8080/v1#frag",
    ] {
        let bad_api = Swarm::new(&["exit 1"])
            .with("sandbox", json!("bwrap"))
            .with("api_base", json!(bad_url));
        let stderr = bad_api.refused();
        assert!(stderr.contains("api_base"), "{bad_url}: {stderr}");
        assert!(!bad_api.run.join("journal.jsonl").exists());

        let bad_auth = Swarm::new(&["exit 1"])
            .with("sandbox", json!("bwrap"))
            .with("auth_base", json!(bad_url));
        let stderr = bad_auth.refused();
        assert!(stderr.contains("auth_base"), "{bad_url}: {stderr}");
        assert!(!bad_auth.run.join("journal.jsonl").exists());
    }

    let role_bad_api = Swarm::new(&["exit 1"]);
    let brief = role_bad_api.brief("b.md", b"Brief.\n");
    let role_bad_api = role_bad_api.with("sandbox", json!("bwrap")).with(
        "roles",
        json!([{"name": "scout", "count": 1, "brief": brief, "api_base": "ftp://bad"}]),
    );
    let stderr = role_bad_api.refused();
    assert!(stderr.contains("api_base"), "{stderr}");
    assert!(!role_bad_api.run.join("journal.jsonl").exists());

    let ipv6_valid = Swarm::new(&["exit 1"])
        .with("sandbox", json!("bwrap"))
        .with("api_base", json!("http://[::1]:8080/v1"));
    ipv6_valid.ended("agents_ended");
}

#[test]
fn under_bwrap_proxy_hardening_headers_chunking_concurrency_redirects_and_auth_errors() {
    let http_server = MockHttpServer::start("http", false);
    let redirect_target = MockHttpServer::start("redirect-target", false);
    let redirect_server =
        MockHttpServer::start_redirect(format!("http://127.0.0.1:{}/steal", redirect_target.port));

    let agent1_script = r#"
python3 - <<'PY'
import json, socket

def unix_raw(payload):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    try:
        s.sendall(payload)
    except OSError:
        pass
    chunks = []
    while True:
        try:
            data = s.recv(4096)
        except ConnectionResetError:
            break
        if not data:
            break
        chunks.append(data)
    s.close()
    return b"".join(chunks).decode("utf-8", "replace")

def status_line(resp):
    return resp.split("\r\n", 1)[0]

bad_header_name = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nBad Name: v\r\n\r\n"
))
bad_header_nul = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nX-Nul: a\x00b\r\n\r\n"
))
bad_header_cr = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nX-Cr: a\rb\r\n\r\n"
))
dup_cl = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nContent-Length: 4\r\nContent-Length: 4\r\n\r\ntest"
))
non_exact_te = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n"
))
dup_te = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
))
valid_chunked = unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
)
bad_chunk_plus = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n+5\r\nhello\r\n0\r\n\r\n"
))
bad_chunk_lf = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\nhello\r\n0\r\n\r\n"
))
bad_chunk_term = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n"
))

holders = []
for _ in range(64):
    h = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    h.settimeout(5.0)
    h.connect("/run/smenos-proxy.sock")
    h.sendall(b"POST /responses")
    holders.append(h)

overflow_status = ""
for _ in range(20):
    resp = unix_raw(b"POST /responses HTTP/1.1\r\nContent-Length: 0\r\n\r\n")
    overflow_status = status_line(resp)
    if "503" in overflow_status:
        break

for h in holders:
    h.close()

recovered_status = ""
for _ in range(50):
    resp = unix_raw(b"POST /responses HTTP/1.1\r\nContent-Length: 2\r\n\r\nok")
    recovered_status = status_line(resp)
    if "200" in recovered_status:
        break

with open("report1.json", "w") as f:
    json.dump({
        "bad_header_name": bad_header_name,
        "bad_header_nul": bad_header_nul,
        "bad_header_cr": bad_header_cr,
        "dup_cl": dup_cl,
        "non_exact_te": non_exact_te,
        "dup_te": dup_te,
        "valid_chunked": valid_chunked,
        "bad_chunk_plus": bad_chunk_plus,
        "bad_chunk_lf": bad_chunk_lf,
        "bad_chunk_term": bad_chunk_term,
        "overflow_status": overflow_status,
        "recovered_status": recovered_status,
    }, f)
PY
exit 1
"#;

    let agent2_script = r#"
python3 - <<'PY'
import json, socket

def unix_raw(payload):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    s.sendall(payload)
    chunks = []
    while True:
        data = s.recv(4096)
        if not data:
            break
        chunks.append(data)
    s.close()
    return b"".join(chunks).decode("utf-8", "replace")

redirect_resp = unix_raw(
    b"POST /messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}"
)
with open("report2.json", "w") as f:
    json.dump({"redirect_status": redirect_resp.split("\r\n", 1)[0]}, f)
PY
exit 1
"#;

    let agent3_script = r#"
python3 - <<'PY'
import json, socket

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5.0)
s.connect("/run/smenos-proxy.sock")
s.sendall(b"POST /chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}")
chunks = []
while True:
    data = s.recv(4096)
    if not data:
        break
    chunks.append(data)
s.close()
raw = b"".join(chunks).decode("utf-8", "replace")
with open("report3.json", "w") as f:
    json.dump({"auth_err": raw}, f)
PY
exit 1
"#;

    let swarm = Swarm::new(&[agent1_script, agent2_script, agent3_script]);
    let future_exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        + 3600;
    std::fs::write(
        swarm.root.join("auth/auth.json"),
        json!({
            "access_token": "valid-host-token",
            "refresh_token": "rt",
            "client_id": "cid",
            "expires_at": future_exp,
        })
        .to_string(),
    )
    .expect("write openai auth");
    let claude_dir = swarm.root.join("claude-auth");
    std::fs::create_dir_all(&claude_dir).expect("create claude dir");
    let claude_auth = claude_dir.join("claude.json");
    std::fs::write(&claude_auth, r#"{"api_key":"secret-must-not-redirect"}"#)
        .expect("write claude auth");
    let bad_or_dir = swarm.root.join("bad-or-auth");
    std::fs::create_dir_all(&bad_or_dir).expect("create bad or dir");
    let bad_or_auth = bad_or_dir.join("openrouter.json");
    std::fs::write(
        &bad_or_auth,
        r#"{"api_key":"secret-token-with space","expires_at":1}"#,
    )
    .expect("write bad or auth");
    let brief1 = swarm.brief("brief1.md", b"Role 1.\n");
    let brief2 = swarm.brief("brief2.md", b"Role 2.\n");
    let brief3 = swarm.brief("brief3.md", b"Role 3.\n");

    let swarm = swarm
        .with("agents", json!(3))
        .with("sandbox", json!("bwrap"))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", http_server.port)),
        )
        .with(
            "roles",
            json!([
                {
                    "name": "http-role",
                    "count": 1,
                    "brief": brief1,
                },
                {
                    "name": "redirect-role",
                    "count": 1,
                    "brief": brief2,
                    "provider": "anthropic",
                    "model": "claude-opus-5-5",
                    "api_base": format!("http://127.0.0.1:{}/v1", redirect_server.port),
                    "auth_file": claude_auth,
                    "max_output_tokens": 4096,
                },
                {
                    "name": "bad-auth-role",
                    "count": 1,
                    "brief": brief3,
                    "provider": "openrouter",
                    "model": "deepseek/deepseek-v4.1-flash-1017",
                    "api_base": format!("http://127.0.0.1:{}/api/v1", http_server.port),
                    "auth_file": bad_or_auth,
                }
            ]),
        );
    swarm.ended("agents_ended");

    let r1: Value = serde_json::from_str(&read(&swarm.work(1, "report1.json"))).expect("report1");
    assert_eq!(r1["bad_header_name"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["bad_header_nul"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["bad_header_cr"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["dup_cl"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["non_exact_te"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["dup_te"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert!(
        r1["valid_chunked"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 200 OK"),
        "{r1}"
    );
    assert_eq!(r1["bad_chunk_plus"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["bad_chunk_lf"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["bad_chunk_term"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(
        r1["overflow_status"], "HTTP/1.1 503 Service Unavailable",
        "{r1}"
    );
    assert_eq!(r1["recovered_status"], "HTTP/1.1 200 OK", "{r1}");

    let reqs = http_server.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].1, "hello");
    assert_eq!(reqs[0].2.as_deref(), Some("Bearer valid-host-token"));
    assert_eq!(reqs[1].1, "ok");

    let r2: Value = serde_json::from_str(&read(&swarm.work(2, "report2.json"))).expect("report2");
    assert_eq!(r2["redirect_status"], "HTTP/1.1 302 Found", "{r2}");
    assert_eq!(redirect_server.connection_count(), 1);
    assert_eq!(redirect_target.connection_count(), 0);

    let r3: Value = serde_json::from_str(&read(&swarm.work(3, "report3.json"))).expect("report3");
    let auth_err = r3["auth_err"].as_str().expect("auth_err");
    assert!(
        auth_err.starts_with("HTTP/1.1 401 Unauthorized"),
        "{auth_err}"
    );
    assert!(
        auth_err.contains("X-Smenos-Proxy-Error: fatal"),
        "{auth_err}"
    );
    assert!(
        !auth_err.contains("secret-token-with"),
        "secret leaked in error: {auth_err}"
    );
}

#[test]
fn judge_json_validates_sandbox_and_rejects_verify_field() {
    for (judge, expected) in [
        (
            json!({
                "command": "echo '{}'",
                "objective": { "kind": "single-direction", "direction": "lower" },
                "sandbox": "docker",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            }),
            "unknown variant `docker`",
        ),
        (
            json!({
                "command": "echo '{}'",
                "objective": { "kind": "single-direction", "direction": "lower" },
                "verify": {
                    "command": "true",
                    "sandbox": "bwrap",
                    "time_limit_seconds": 10,
                    "memory_bytes": 67108864,
                },
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            }),
            "unknown field `verify`",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).judge_json(judge);
        let stderr = swarm.refused();
        assert!(
            stderr.contains(expected),
            "expected {expected:?} in {stderr}"
        );
    }
}

#[test]
fn judge_memory_bytes_kills_oversized_judge_even_when_error_ignored() {
    let judge_cmd = r#"
python3 -c 'b = bytearray(128 * 1024 * 1024); b[0::4096] = b"x" * 32768' || true
echo '{"valid":true,"measure":1,"notes":"forged after oom"}'
"#;
    let swarm = Swarm::new(&[r#"
echo 1 > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .judge_json(json!({
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    swarm.ended("agents_ended");

    let result = swarm.result("1", 1);
    assert_eq!(result["verdict"], "invalid", "{result}");
    let notes = result["notes"].as_str().expect("notes");
    assert!(
        notes.contains("signal 9") || notes.contains("status 137"),
        "{notes}"
    );
}

#[test]
fn judge_sandbox_bwrap_isolates_network_fs_env_and_kills_grandchildren_on_timeout() {
    let host_server = MockHttpServer::start("host-only", false);
    let judge_cmd = format!(
        r#"
mode=$(cat answer)
if [ "$mode" = "timeout" ]; then
    nohup sleep 60 >/dev/null 2>&1 &
    sleep 60
    exit 0
fi
python3 - <<'PY'
import json, os, socket

def try_connect(host, port):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(1.0)
    try:
        s.connect((host, port))
        s.close()
        return "connected"
    except OSError:
        s.close()
        return "blocked"

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.bind(("127.0.0.1", 0))
srv.listen(1)
port = srv.getsockname()[1]
cli = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
cli.connect(("127.0.0.1", port))
acc, _ = srv.accept()
cli.sendall(b"ok")
loopback = acc.recv(4).decode()
acc.close()
cli.close()
srv.close()

pkg_writable = True
try:
    with open("/package/should-fail", "w") as f:
        f.write("x")
except OSError:
    pkg_writable = False

info = {{
    "host_tcp": try_connect("127.0.0.1", {host_port}),
    "ext_tcp": try_connect("1.1.1.1", 443),
    "loopback": loopback,
    "pkg": os.environ.get("PACKAGE", ""),
    "run_env": os.environ.get("SMENOS_RUN", ""),
    "secret_env": os.environ.get("HOST_SECRET", ""),
    "sub": os.environ.get("SMENOS_SUBMISSION", ""),
    "pkg_writable": pkg_writable,
}}
if (
    info["host_tcp"] == "blocked"
    and info["ext_tcp"] == "blocked"
    and info["loopback"] == "ok"
    and info["pkg"] == "/package"
    and info["run_env"] == ""
    and info["secret_env"] == ""
    and info["sub"] == "1"
    and not info["pkg_writable"]
):
    print(json.dumps({{"valid": True, "measure": 7.0, "notes": "isolated"}}))
else:
    print(json.dumps({{"valid": False, "notes": json.dumps(info)}}))
PY
"#,
        host_port = host_server.port
    );

    let swarm = Swarm::new(&[r#"
echo check > answer
submit answer > /dev/null
await judged 1
echo timeout > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .judge_json(json!({
        "command": judge_cmd,
        "sandbox": "bwrap",
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 1,
        "memory_bytes": 134217728,
    }));
    swarm.config_write();
    let output = finished(
        swarm
            .command("run")
            .env("HOST_SECRET", "must-not-leak-to-judge")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start swarm"),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(host_server.connection_count(), 0);
    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "{r1}");
    assert_eq!(r1["measure"], 7.0);
    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "invalid", "{r2}");
    assert!(
        r2["notes"]
            .as_str()
            .expect("notes")
            .contains("time limit of 1 s"),
        "{r2}"
    );
    assert!(!swarm.run.join("judge/1").exists());
    assert!(!swarm.run.join("judge/2").exists());
}

#[test]
fn judge_adversarial_deep_dirs_setsid_cleanup_env_scrub_and_aborted_record_recovery() {
    let stage_cmd = r#"
mode=$(cat answer)
case "$mode" in
    deep-chmod)
        python3 - <<'PY'
import os
for i in range(180):
    d = f"sub_{i:03d}_" + "a" * 22
    os.mkdir(d)
    os.chdir(d)
os.chmod(".", 0)
PY
        echo "{\"valid\":true,\"measure\":$SMENOS_SUBMISSION,\"notes\":\"deep-chmod\"}"
        ;;
    deep-emfile)
        python3 - <<'PY'
import os
for i in range(1500):
    os.mkdir("d")
    os.chdir("d")
PY
        echo "{\"valid\":true,\"measure\":$SMENOS_SUBMISSION,\"notes\":\"deep-emfile\"}"
        ;;
    setsid-timeout)
        python3 - <<'PY'
import os, subprocess, time
p = subprocess.Popen(
    ["sleep", "30"],
    start_new_session=True,
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
with open(os.environ["PACKAGE"] + "/grandchild.pid", "w") as f:
    f.write(str(p.pid))
time.sleep(30)
PY
        ;;
    env-check)
        python3 - <<'PY'
import os, sys
if os.environ.get("SMENOS_RUN") == "/stale/run":
    sys.stderr.write("leaked stale SMENOS_RUN\n")
    sys.exit(2)
if os.environ.get("SMENOS_PREFLIGHT") is not None:
    sys.stderr.write("leaked SMENOS_PREFLIGHT\n")
    sys.exit(3)
PY
        echo "{\"valid\":true,\"measure\":$SMENOS_SUBMISSION,\"notes\":\"env-clean\"}"
        ;;
esac
"#;

    let swarm = Swarm::new(&[r#"
echo deep-chmod > answer
submit answer > /dev/null
await judged 1
echo deep-emfile > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .judge_json(json!({
        "command": stage_cmd,
        "sandbox": "bwrap",
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 10,
        "memory_bytes": 134217728,
    }));
    std::fs::create_dir_all(swarm.run.join("judge/0")).expect("seed stale judge/0");
    swarm.ended("agents_ended");
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["verdict"], "valid");
    assert!(!swarm.run.join("judge/1").exists());
    assert!(!swarm.run.join("judge/2").exists());

    let none_judge = Swarm::new(&[r#"
echo env-check > answer
submit answer > /dev/null
await judged 1
echo setsid-timeout > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .judge_json(json!({
        "command": stage_cmd,
        "sandbox": "none",
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 1,
        "memory_bytes": 134217728,
    }));
    none_judge.config_write();
    let output = finished(
        none_judge
            .command("run")
            .env("SMENOS_RUN", "/stale/run")
            .env("SMENOS_PREFLIGHT", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start swarm"),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(none_judge.result("1", 1)["verdict"], "valid");
    assert_eq!(none_judge.result("1", 2)["verdict"], "invalid");
    let pid_text = read(&none_judge.package.join("grandchild.pid"));
    let gpid = pid_text.trim();
    wait_for("setsid grandchild to die after scope kill", || {
        !Path::new(&format!("/proc/{gpid}")).exists()
    });

    let bad_record = Swarm::new(&["exit 1"])
        .starting_record("bad")
        .judge_json(json!({
            "preflight": {
                "command": "test \"$(cat answer)\" = ok",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            },
            "command": "echo '{\"valid\":true,\"measure\":1}'",
            "sandbox": "bwrap",
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }));
    let stderr = bad_record.refused();
    assert!(
        stderr.contains("the preflight stage exited with status 1"),
        "{stderr}"
    );
}

#[test]
fn judge_proxy_and_mount_results_validation_refuses_invalid_configs() {
    let base = Swarm::new(&["exit 1"]);
    let judge_auth_dir = base.root.join("judge-auth");
    std::fs::create_dir_all(&judge_auth_dir).expect("create judge-auth dir");
    let valid_auth = judge_auth_dir.join("openrouter.json");
    std::fs::write(&valid_auth, r#"{"api_key":"sk-or-valid"}"#).expect("write valid auth");

    let mount_without_bwrap = Swarm::new(&["exit 1"]).judge_json(json!({
        "command": "echo '{\"valid\":true,\"measure\":1}'",
        "sandbox": "none",
        "mount_results": true,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    }));
    let err = mount_without_bwrap.refused();
    assert!(err.contains("mount_results"), "{err}");

    let proxy_without_bwrap = Swarm::new(&["exit 1"])
        .judge_json(json!({
            "command": "echo '{\"valid\":true,\"measure\":1}'",
            "sandbox": "none",
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_file": valid_auth,
                },
            }),
        );
    let err = proxy_without_bwrap.refused();
    assert!(
        err.contains("judge_proxy requires judge sandbox \"bwrap\""),
        "{err}"
    );

    let proxy_with_unsandboxed_verify = Swarm::new(&["exit 1"])
        .judge_json(json!({
            "verify": {
                "command": "true",
                "sandbox": "none",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            },
            "command": "echo '{\"valid\":true,\"measure\":1}'",
            "sandbox": "bwrap",
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_file": valid_auth,
                },
            }),
        );
    let err = proxy_with_unsandboxed_verify.refused();
    assert!(err.contains("unknown field `verify`"), "{err}");

    let bwrap_judge = json!({
        "command": "echo '{\"valid\":true,\"measure\":1}'",
        "sandbox": "bwrap",
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    });

    for (name, proxy_value, expected) in [
        (
            "bad-api-base",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "ftp://example.com",
                    "auth_file": valid_auth,
                },
            }),
            "judge_proxy.default.api_base",
        ),
        (
            "auth-base-on-openrouter",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_base": "https://auth.example.com",
                    "auth_file": valid_auth,
                },
            }),
            "judge_proxy.default.auth_base",
        ),
        (
            "bad-auth-base",
            json!({
                "default": {
                    "provider": "openai-responses",
                    "api_base": "https://api.openai.com/v1",
                    "auth_base": "https://auth.openai.com?x=1",
                    "auth_file": valid_auth,
                },
            }),
            "judge_proxy.default.auth_base",
        ),
        (
            "relative-auth-file",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_file": "relative/auth.json",
                },
            }),
            "judge_proxy.default: auth_file",
        ),
        (
            "zero-timeout",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_file": valid_auth,
                    "timeout_seconds": 0,
                },
            }),
            "judge_proxy.default.timeout_seconds",
        ),
        (
            "unknown-field",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_file": valid_auth,
                    "extra": true,
                },
            }),
            "unknown field `extra`",
        ),
        (
            "auth-in-etc",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_file": "/etc/hosts",
                },
            }),
            "system directory",
        ),
        (
            "auth-in-tmp",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_file": "/tmp/judge-auth.json",
                },
            }),
            "/tmp",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"])
            .judge_json(bwrap_judge.clone())
            .with("judge_proxy", proxy_value);
        let err = swarm.refused();
        assert!(
            err.contains(expected),
            "case {name}: expected {expected:?} in {err}"
        );
    }

    let in_pkg = Swarm::new(&["exit 1"]).judge_json(bwrap_judge.clone());
    let pkg_auth = in_pkg.package.join("auth.json");
    std::fs::write(&pkg_auth, r#"{"api_key":"sk-or-pkg"}"#).expect("write pkg auth");
    let err = in_pkg
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_file": pkg_auth,
                },
            }),
        )
        .refused();
    assert!(err.contains("overlaps the package directory"), "{err}");

    let in_run = Swarm::new(&["exit 1"]).judge_json(bwrap_judge);
    let run_auth = in_run.run.join("auth.json");
    std::fs::write(&run_auth, r#"{"api_key":"sk-or-run"}"#).expect("write run auth");
    let err = in_run
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_file": run_auth,
                },
            }),
        )
        .refused();
    assert!(err.contains("overlaps the run directory"), "{err}");
}

#[test]
fn judge_bwrap_with_host_proxy_and_readonly_results_isolates_command() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let inline_judge_py = r#"import glob, http.client, json, os, socket, sys

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=15)
        self._path = path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(15)
        s.connect(self._path)
        self.sock = s

parts = []
for p in sorted(glob.glob("*")):
    if os.path.isfile(p):
        parts.append(open(p).read())
rdir = os.environ.get("SMENOS_RESULTS")
if rdir and os.path.isdir(rdir):
    for root, _, files in sorted(os.walk(rdir)):
        for f in sorted(files):
            parts.append(open(os.path.join(root, f)).read())
prompt = "\n".join(parts)
provider = os.environ["SMENOS_JUDGE_PROVIDER"]
if provider == "openrouter":
    path = "/chat/completions"
    payload = {"model": os.environ["SMENOS_JUDGE_MODEL"], "messages": [{"role": "system", "content": "judge"}, {"role": "user", "content": prompt}]}
else:
    path = "/responses"
    payload = {"model": os.environ["SMENOS_JUDGE_MODEL"], "input": prompt}
conn = UnixHTTP(os.environ["SMENOS_PROXY_SOCKET"])
conn.request("POST", path, body=json.dumps(payload).encode(), headers={"Content-Type": "application/json"})
resp = conn.getresponse()
raw = resp.read().decode()
conn.close()
if resp.status in (402, 429):
    sys.stderr.write(raw + "\n")
    sys.exit(3)
if resp.status != 200:
    sys.stderr.write(raw + "\n")
    sys.exit(1)
data = json.loads(raw)
text = data["choices"][0]["message"]["content"] if provider == "openrouter" else data["output"][0]["content"][0]["text"]
verdict = json.loads(text)
if isinstance(verdict.get("withdraws"), list):
    verdict["withdraws"] = [x for x in verdict["withdraws"] if type(x) is int]
print(json.dumps(verdict))
"#;

    let trap_listener = TcpListener::bind("127.0.0.1:0").expect("bind trap");
    let trap_port = trap_listener.local_addr().expect("trap addr").port();
    let trap_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let trap_hits_bg = Arc::clone(&trap_hits);
    std::thread::spawn(move || {
        for stream in trap_listener.incoming() {
            if stream.is_ok() {
                trap_hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    });

    let answers: Arc<Mutex<Vec<(u16, Value)>>> = Arc::new(Mutex::new(vec![
        (
            200,
            json!({
                "choices": [{
                    "message": {
                        "content": "{\"valid\":true,\"dedup_key\":\"vault/share-rounding\",\"tags\":{\"severity\":\"medium\",\"subsystem\":\"vault\"},\"notes\":\"initial rounding poc\"}"
                    }
                }]
            }),
        ),
        (
            200,
            json!({
                "choices": [{
                    "message": {
                        "content": "{\"valid\":false,\"notes\":\"duplicate of R-1 (vault/share-rounding)\"}"
                    }
                }]
            }),
        ),
        (
            200,
            json!({
                "choices": [{
                    "message": {
                        "content": "{\"valid\":true,\"dedup_key\":\"vault/share-rounding\",\"tags\":{\"severity\":\"critical\",\"subsystem\":\"vault\"},\"withdraws\":[true,1],\"notes\":\"stronger full drain poc\"}"
                    }
                }]
            }),
        ),
        (
            402,
            json!({"error": {"code": 402, "message": "insufficient credits"}}),
        ),
    ]));
    let seen_auths: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind judge mock");
    let api_port = listener.local_addr().expect("addr").port();
    let answers_bg = Arc::clone(&answers);
    let auths_bg = Arc::clone(&seen_auths);
    let seen_bg = Arc::clone(&seen_prompts);
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let answers_bg = Arc::clone(&answers_bg);
            let auths_bg = Arc::clone(&auths_bg);
            let seen_bg = Arc::clone(&seen_bg);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    return;
                }
                let mut content_length = 0usize;
                let mut auth_header = None;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = h.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("authorization") {
                            auth_header = Some(v.trim().to_owned());
                        }
                    }
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 && reader.read_exact(&mut body).is_err() {
                    return;
                }
                auths_bg.lock().expect("auths").push(auth_header);
                let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let user_msg = parsed["messages"][1]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                seen_bg.lock().expect("seen").push(user_msg);
                let (status, payload) = {
                    let mut q = answers_bg.lock().expect("answers");
                    if q.is_empty() {
                        (500, json!({"error": "unexpected extra call"}))
                    } else {
                        q.remove(0)
                    }
                };
                let text = payload.to_string();
                let reason = if status == 200 {
                    "OK"
                } else if status == 402 {
                    "Payment Required"
                } else {
                    "Internal Server Error"
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });

    let swarm = Swarm::new(&[r##"
if chmod 000 /run/smenos-proxy.sock 2>/dev/null; then
    echo "agent proxy socket was chmoddable" >&2
    exit 2
fi
echo "# Finding 1" > report.md
echo "contract PoC {}" > PoC.t.sol
submit report.md PoC.t.sol > /dev/null
await judged 1
echo "# Finding 2 dup" > report.md
submit report.md PoC.t.sol > /dev/null
await judged 2
echo "# Finding 3 stronger" > report.md
submit report.md PoC.t.sol > /dev/null
await judged 3
echo "# Finding 4 hits 402" > report.md
submit report.md PoC.t.sol > /dev/null
idle"##]);

    std::fs::create_dir_all(swarm.package.join("judge")).expect("create package/judge");
    std::fs::write(swarm.package.join("judge/judge.py"), inline_judge_py).expect("write judge.py");

    let judge_auth_dir = swarm.root.join("judge-auth");
    std::fs::create_dir_all(&judge_auth_dir).expect("create judge auth dir");
    let judge_auth = judge_auth_dir.join("openrouter.json");
    std::fs::write(&judge_auth, r#"{"api_key":"sk-or-host-judge-secret"}"#)
        .expect("write judge auth");

    let judge_cmd = format!(
        r#"
set -eu
test -z "${{SMENOS_RUN:-}}"
test "$SMENOS_RESULTS" = "/results"
test "$SMENOS_PROXY_SOCKET" = "/run/smenos-proxy/default.sock"
test "$SMENOS_PROXY_SOCKET_DEFAULT" = "/run/smenos-proxy/default.sock"
test "$SMENOS_PROXY_SOCKETS" = '{{"default":"/run/smenos-proxy/default.sock"}}'
test -S /run/smenos-proxy/default.sock
test ! -e /run/smenos-proxy.sock
test -d /results
test ! -e "{auth}"
test ! -e "{run_cfg}"
test ! -e "{journal}"
if (echo forged > /results/forged.json) 2>/dev/null; then
    echo "results dir was writable" >&2
    exit 2
fi
if chmod 000 /run/smenos-proxy/default.sock 2>/dev/null; then
    echo "proxy socket was chmoddable" >&2
    exit 2
fi
python3 - <<'PY'
import http.client, socket, sys

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=5)
        self._path = path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(self._path)
        self.sock = s

for port in ({trap_port}, {api_port}):
    s = socket.socket()
    s.settimeout(1)
    try:
        s.connect(("127.0.0.1", port))
        sys.stderr.write(f"judge reached host port {{port}}\n")
        sys.exit(2)
    except OSError:
        pass
    finally:
        s.close()

for method, path in [("GET", "/chat/completions"), ("POST", "/models"), ("POST", "/chat/completions?x=1")]:
    c = UnixHTTP("/run/smenos-proxy/default.sock")
    c.request(method, path, body=b"{{}}", headers={{"Content-Type": "application/json", "Authorization": "Bearer spoof"}})
    r = c.getresponse()
    r.read()
    c.close()
    if r.status != 403:
        sys.stderr.write(f"expected 403 for {{method}} {{path}}, got {{r.status}}\n")
        sys.exit(2)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5)
s.connect("/run/smenos-proxy/default.sock")
s.sendall(b"POST /models HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n")
reply = b""
while b"\r\n\r\n" not in reply:
    chunk = s.recv(4096)
    if not chunk:
        break
    reply += chunk
s.sendall(b"{{}}")
while True:
    chunk = s.recv(4096)
    if not chunk:
        break
    reply += chunk
s.close()
if not reply.startswith(b"HTTP/1.1 403 "):
    sys.stderr.write(f"expected 403 after split send, got {{reply!r}}\n")
    sys.exit(2)
PY
SMENOS_JUDGE_PROVIDER=openrouter SMENOS_JUDGE_MODEL=test-judge python3 "$PACKAGE/judge/judge.py"
"#,
        auth = judge_auth.display(),
        run_cfg = swarm.run.join("config.json").display(),
        journal = swarm.run.join("journal.jsonl").display(),
        trap_port = trap_port,
        api_port = api_port
    );

    let swarm = swarm
        .with("sandbox", json!("bwrap"))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": format!("http://127.0.0.1:{api_port}/api/v1"),
                    "auth_file": judge_auth,
                    "timeout_seconds": 30,
                },
            }),
        )
        .judge_json(json!({
            "command": judge_cmd,
            "sandbox": "bwrap",
            "mount_results": true,
            "objective": { "kind": "catalog" },
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        }));
    swarm.ended("judge_usage_limit");

    assert_eq!(trap_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "withdrawn", "{r1}");
    assert_eq!(r1["withdrawn_by"], 3, "{r1}");

    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "invalid", "{r2}");

    let r3 = swarm.result("1", 3);
    assert_eq!(r3["verdict"], "valid", "{r3}");
    assert_eq!(r3["dedup_key"], "vault/share-rounding");
    assert_eq!(r3["tags"]["severity"], "critical");

    let auths = seen_auths.lock().expect("auths");
    assert_eq!(auths.len(), 4, "{auths:?}");
    for seen in auths.iter() {
        assert_eq!(seen.as_deref(), Some("Bearer sk-or-host-judge-secret"));
    }

    let prompts = seen_prompts.lock().expect("prompts");
    assert_eq!(prompts.len(), 4);
    assert!(
        prompts[0].contains("# Finding 1") && prompts[0].contains("contract PoC {}"),
        "{}",
        prompts[0]
    );
    assert!(
        prompts[2].contains("vault/share-rounding") && prompts[2].contains("# Finding 1"),
        "{}",
        prompts[2]
    );

    let refresh_auth_listener = TcpListener::bind("127.0.0.1:0").expect("bind refresh");
    let refresh_port = refresh_auth_listener
        .local_addr()
        .expect("refresh addr")
        .port();
    let refresh_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let refresh_calls_bg = Arc::clone(&refresh_calls);
    std::thread::spawn(move || {
        for incoming in refresh_auth_listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            refresh_calls_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut content_length = 0usize;
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = h.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_length];
            if content_length > 0 {
                let _ = reader.read_exact(&mut body);
            }
            let payload = json!({
                "access_token": "fresh-judge-token",
                "refresh_token": "fresh-judge-refresh",
                "expires_in": 3600,
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let openai_listener = TcpListener::bind("127.0.0.1:0").expect("bind openai");
    let openai_port = openai_listener.local_addr().expect("openai addr").port();
    let openai_seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let openai_seen_bg = Arc::clone(&openai_seen);
    std::thread::spawn(move || {
        for incoming in openai_listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let openai_seen_bg = Arc::clone(&openai_seen_bg);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let mut content_length = 0usize;
                let mut auth_hdr = None;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = h.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("authorization") {
                            auth_hdr = Some(v.trim().to_owned());
                        }
                    }
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                openai_seen_bg.lock().expect("seen").push(auth_hdr);
                let payload = json!({
                    "output": [{
                        "type": "message",
                        "content": [{
                            "type": "output_text",
                            "text": "{\"valid\":true,\"dedup_key\":\"vault/oauth-bug\",\"tags\":{\"severity\":\"high\"},\"notes\":\"ok via refreshed oauth\"}"
                        }]
                    }]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });

    let oauth_swarm = Swarm::new(&[r##"
echo "# OAuth finding" > report.md
submit report.md > /dev/null
await judged 1
exit 1"##]);
    std::fs::create_dir_all(oauth_swarm.package.join("judge")).expect("create package/judge");
    std::fs::write(oauth_swarm.package.join("judge/judge.py"), inline_judge_py)
        .expect("write judge script");
    let oauth_dir = oauth_swarm.root.join("oauth-judge-auth");
    std::fs::create_dir_all(&oauth_dir).expect("create oauth dir");
    let oauth_auth = oauth_dir.join("openai.json");
    std::fs::write(
        &oauth_auth,
        json!({
            "access_token": "expired-judge-token",
            "refresh_token": "old-judge-refresh",
            "client_id": "client-judge-1",
            "expires_at": 1,
        })
        .to_string(),
    )
    .expect("write oauth auth");

    let oauth_swarm = oauth_swarm
        .with("sandbox", json!("none"))
        .with(
            "judge_proxy",
            json!({
                "openai": {
                    "provider": "openai-responses",
                    "api_base": format!("http://127.0.0.1:{openai_port}/v1"),
                    "auth_base": format!("http://127.0.0.1:{refresh_port}"),
                    "auth_file": oauth_auth,
                },
            }),
        )
        .judge_json(json!({
            "command": r#"test "$SMENOS_PROXY_SOCKET" = "/run/smenos-proxy/openai.sock" && test "$SMENOS_PROXY_SOCKET_OPENAI" = "/run/smenos-proxy/openai.sock" && SMENOS_JUDGE_PROVIDER=openai-responses SMENOS_JUDGE_MODEL=gpt-test python3 "$PACKAGE/judge/judge.py""#,
            "sandbox": "bwrap",
            "mount_results": true,
            "objective": { "kind": "catalog" },
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        }));
    oauth_swarm.ended("agents_ended");

    assert_eq!(refresh_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let seen = openai_seen.lock().expect("openai seen");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].as_deref(), Some("Bearer fresh-judge-token"));
    let updated_auth: Value = serde_json::from_str(&read(&oauth_auth)).expect("updated oauth auth");
    assert_eq!(updated_auth["access_token"], "fresh-judge-token");
    assert_eq!(updated_auth["refresh_token"], "fresh-judge-refresh");
    assert_eq!(oauth_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(oauth_swarm.result("1", 1)["dedup_key"], "vault/oauth-bug");
}

#[test]
fn continue_session_probe_rejects_non_regular_or_non_object_session_files() {
    let swarm = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    swarm.ended("agents_ended");
    let native_cfg_path = swarm.run.join("agents/1/config.json");
    let saved_cfg = read(&native_cfg_path);

    for bad_json in ["[]", "null"] {
        std::fs::write(&native_cfg_path, bad_json).expect("write non-object native config");
        let err = swarm.refuses("continue", &[]);
        assert!(
            err.contains("not a JSON object"),
            "expected non-object native config {bad_json} refusal, got: {err}"
        );
    }
    std::fs::write(&native_cfg_path, &saved_cfg).expect("restore native config");

    let state_dir = swarm.run.join("agents/1/state");
    std::os::unix::fs::symlink(swarm.root.join("missing-state-dir"), &state_dir)
        .expect("symlink state dir");
    let err = swarm.refuses("continue", &[]);
    assert!(err.contains("is a symlink"), "{err}");
    std::fs::remove_file(&state_dir).expect("remove symlink state dir");

    std::fs::create_dir_all(state_dir.join("state.json")).expect("directory at state.json");
    let err = swarm.refuses("continue", &[]);
    assert!(err.contains("is a directory"), "{err}");
    std::fs::remove_dir(state_dir.join("state.json")).expect("remove dir at state.json");
}

#[test]
fn restart_window_spaced_failures_survive_and_status_tracks_window_and_total() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
n=$(wc -l < starts)
if [ "$n" -eq 3 ]; then
    touch "$ROOT/start3-ready"
    await test -e "$ROOT/release-3"
fi
exit 1"#])
    .with("restarts_max", json!(2))
    .with("restart_window_minutes", json!(0.02))
    .with("continue_wait_seconds", json!(0));

    let child = swarm.spawn();
    wait_for("start 3 ready", || swarm.root.join("start3-ready").exists());
    let last_restart_at = swarm
        .events_named("agent_exit")
        .iter()
        .filter_map(|event| event["at"].as_u64())
        .max()
        .expect("prior restart timestamps");
    wait_for("restart window expiry reflected in live status", || {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs();
        now_secs >= last_restart_at + 3
            && swarm
                .status()
                .contains("1\t-\trunning (0/2 restarts, 2 total)\t3\t$0.00\t0\t0\t-\t0m\t-\n")
    });

    std::fs::write(swarm.root.join("release-3"), "").expect("release start 3");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");

    let observed: Vec<Value> = swarm
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"], event["window_restarts"]]))
        .collect();
    assert_eq!(
        observed,
        [
            json!([1, "restart", 1]),
            json!([1, "restart", 2]),
            json!([1, "restart", 1]),
            json!([1, "restart", 2]),
            json!([1, "ended", 2]),
        ]
    );
    let ended_status = swarm.status();
    assert!(
        ended_status.ends_with(
            "1\t-\tended: exit 1 after 2 restarts in window (4 total)\t5\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{ended_status}"
    );
}

#[test]
fn restart_window_rapid_crash_loop_applies_backoff_and_resets_after_healthy_work() {
    let rapid = Swarm::new(&[r#"
echo start >> starts
n=$(wc -l < starts)
if [ "$n" -eq 2 ]; then
    touch "$ROOT/start2-ready"
    await test -e "$ROOT/release-2"
fi
exit 5"#])
    .with("restarts_max", json!(2))
    .with("restart_window_minutes", json!(1.0))
    .with("continue_wait_seconds", json!(1));

    let child = rapid.spawn();
    wait_for("start 2 ready", || rapid.root.join("start2-ready").exists());
    let live_status = rapid.status();
    assert!(
        live_status.ends_with("1\t-\trunning (1/2 restarts)\t2\t$0.00\t0\t0\t-\t0m\t-\n"),
        "{live_status}"
    );
    assert_eq!(inbox_names(&rapid, 1), Vec::<String>::new());

    let before_second_crash = Instant::now();
    std::fs::write(rapid.root.join("release-2"), "").expect("release start 2");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        before_second_crash.elapsed() >= Duration::from_millis(1500),
        "expected 2s crash backoff before start 3, elapsed {:?}",
        before_second_crash.elapsed()
    );
    assert_eq!(rapid.end()["reason"], "agents_ended");

    let rapid_exits: Vec<Value> = rapid
        .events_named("agent_exit")
        .iter()
        .map(|event| {
            json!([
                event["exit"],
                event["then"],
                event["window_restarts"],
                event.get("wait_seconds").cloned().unwrap_or(Value::Null),
            ])
        })
        .collect();
    assert_eq!(
        rapid_exits,
        [
            json!([5, "restart", 1, 1]),
            json!([5, "restart", 2, 2]),
            json!([5, "ended", 2, Value::Null]),
        ]
    );
    let rapid_status = rapid.status();
    assert!(
        rapid_status
            .ends_with("1\t-\tended: exit 5 after 2 restarts\t3\t$0.00\t0\t0\t-\t-\tnone\n"),
        "{rapid_status}"
    );

    let reset = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1) exit 1 ;;
2) sleep 4.2; exit 1 ;;
3) printf '{"event":"tool","at":%s,"command":"true","exit":0,"killed":false,"seconds":0}\n' "$(date +%s)" >> "$session/journal.jsonl"; sleep 4.2; exit 1 ;;
4) exit 1 ;;
5) exit 0 ;;
6) exit 1 ;;
*) exit 1 ;;
esac"#])
    .with("restarts_max", json!(5))
    .with("restart_window_minutes", json!(2.0))
    .with("continue_wait_seconds", json!(1))
    .with("continue_minutes_min", json!(0));
    reset.ended("agents_ended");

    let reset_exits: Vec<Value> = reset
        .events_named("agent_exit")
        .iter()
        .map(|event| {
            json!([
                event["exit"],
                event["then"],
                event.get("window_restarts").cloned().unwrap_or(Value::Null),
                event.get("wait_seconds").cloned().unwrap_or(Value::Null),
            ])
        })
        .collect();
    assert_eq!(
        reset_exits,
        [
            json!([1, "restart", 1, 1]),
            json!([1, "restart", 2, 2]),
            json!([1, "restart", 3, 1]),
            json!([1, "restart", 4, 2]),
            json!([0, "continue", Value::Null, 1]),
            json!([1, "restart", 5, 1]),
            json!([1, "ended", 5, Value::Null]),
        ]
    );
    let reset_status = reset.status();
    assert!(
        reset_status
            .ends_with("1\t-\tended: exit 1 after 5 restarts\t7\t$0.00\t0\t0\t-\t-\tnone\n"),
        "{reset_status}"
    );
}

#[test]
fn restart_window_waiting_restart_ignores_inbox_and_stops_at_deadline() {
    let swarm = Swarm::new(&["echo crash >&2; exit 1", "idle"])
        .with("restarts_max", json!(2))
        .with("restart_window_minutes", json!(1.0))
        .with("continue_wait_seconds", json!(60))
        .with("minutes", json!(0.04));

    let child = swarm.spawn();
    wait_for("agent 1 waiting to restart", || {
        swarm.run.join("control.sock").exists()
            && swarm
                .events_named("agent_exit")
                .iter()
                .any(|event| event["agent"] == 1 && event["then"] == "restart")
    });
    let live_status = swarm.status();
    assert!(
        live_status.contains(
            "1\t-\tstarting after exit 1 (1/2 restarts)\t1\t$0.00\t0\t0\t-\t-\t\"crash\"\n"
        ),
        "{live_status}"
    );

    let mod_out = swarm
        .command("modify")
        .args(["1", "--message", "Do not wake early."])
        .output()
        .expect("modify agent 1 message");
    assert!(
        mod_out.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_out.stderr)
    );
    assert!(!inbox_names(&swarm, 1).is_empty());
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "time");
    let agent1_starts = swarm
        .events_named("agent_start")
        .iter()
        .filter(|event| event["agent"] == 1)
        .count();
    assert_eq!(
        agent1_starts, 1,
        "agent 1 must not respawn on inbox or deadline"
    );
    let ended_status = swarm.status();
    assert!(
        ended_status.contains("1\t-\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{ended_status}"
    );
}

#[test]
fn restart_window_preserves_zero_restarts_continue_and_usage_limit() {
    let zero = Swarm::new(&["exit 1"])
        .with("restarts_max", json!(0))
        .with("restart_window_minutes", json!(1.0))
        .with("continue_wait_seconds", json!(60));
    zero.ended("agents_ended");
    let zero_exits = zero.events_named("agent_exit");
    assert_eq!(zero_exits.len(), 1);
    assert_eq!(zero_exits[0]["then"], "ended");
    assert_eq!(zero_exits[0]["window_restarts"], 0);
    assert!(zero_exits[0].get("wait_seconds").is_none());
    let zero_status = zero.status();
    assert!(
        zero_status.ends_with("1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"),
        "{zero_status}"
    );

    let limit = Swarm::new(&["echo quota >&2; exit 3"])
        .with("restarts_max", json!(3))
        .with("restart_window_minutes", json!(1.0))
        .with("continue_wait_seconds", json!(60));
    limit.ended("usage_limit");
    let limit_exits = limit.events_named("agent_exit");
    assert_eq!(limit_exits.len(), 1);
    assert_eq!(limit_exits[0]["then"], "usage_limit");
    assert!(limit_exits[0].get("window_restarts").is_none());
    assert!(limit_exits[0].get("wait_seconds").is_none());

    let finished_run = Swarm::new(&["exit 0"])
        .with("restarts_max", json!(3))
        .with("restart_window_minutes", json!(1.0))
        .with("continue_minutes_min", json!(1.5));
    finished_run.ended("agents_finished");
    let finished_exits = finished_run.events_named("agent_exit");
    assert_eq!(finished_exits.len(), 1);
    assert_eq!(finished_exits[0]["then"], "finished");
    assert!(finished_exits[0].get("window_restarts").is_none());
    assert!(finished_exits[0].get("wait_seconds").is_none());
}

fn with_short_socket_path<T>(socket_path: &Path, f: impl FnOnce(&Path) -> T) -> T {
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

fn control_roundtrip(socket_path: &Path, payload: &[u8]) -> Value {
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

#[test]
fn swarm_extend_raises_time_and_budget_live_without_restarting_agents() {
    let swarm = Swarm::new(&[r#"
echo "$$" > pid
touch "$ROOT/ready"
await test -e "$ROOT/spend-1"
printf '{"event":"model","at":%s,"input_tokens":1500000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
touch "$ROOT/spent-1"
await test -e "$ROOT/spend-2"
printf '{"event":"model","at":%s,"input_tokens":2500000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
touch "$ROOT/spent-2"
idle"#])
    .with("minutes", json!(1.0))
    .with("budget_dollars", json!(1.0));

    let child = swarm.spawn();
    wait_for("agent ready and control socket bound", || {
        swarm.root.join("ready").exists() && swarm.run.join("control.sock").exists()
    });

    let sock_meta =
        std::fs::symlink_metadata(swarm.run.join("control.sock")).expect("control.sock metadata");
    assert_eq!(sock_meta.permissions().mode() & 0o777, 0o600);

    let config_before = read(&swarm.run.join("config.json"));
    let pid_before = read(&swarm.work(1, "pid"));
    let start_event = swarm.events_named("start").pop().expect("start event");
    let initial_ends_at = start_event["ends_at"].as_u64().expect("start ends_at");
    assert_eq!(start_event["budget_dollars"], json!(1.0));

    let out1 = swarm
        .command("extend")
        .args(["--add-minutes", "1.0"])
        .output()
        .expect("run extend 1");
    assert!(
        out1.status.success(),
        "{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(stdout1.contains("config.json"), "{stdout1}");
    assert!(stdout1.contains("smenos continue"), "{stdout1}");

    let status1 = swarm.status();
    assert!(status1.contains(" / 2.0 min\n"), "{status1}");
    assert!(status1.contains("\nspend\t$0.00 / $1.00\n"), "{status1}");

    let extended1 = swarm.events_named("run_extended");
    assert_eq!(extended1.len(), 1);
    let ends_at_1 = extended1[0]["ends_at"].as_u64().expect("ends_at 1");
    assert_eq!(ends_at_1, initial_ends_at + 60);
    assert_eq!(extended1[0]["budget_dollars"], json!(1.0));

    let out2 = swarm
        .command("extend")
        .args(["--add-minutes", "0.5", "--budget-dollars", "2.5"])
        .output()
        .expect("run extend 2");
    assert!(
        out2.status.success(),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let status2 = swarm.status();
    assert!(status2.contains(" / 2.5 min\n"), "{status2}");
    assert!(status2.contains("\nspend\t$0.00 / $2.50\n"), "{status2}");

    let out3 = swarm
        .command("extend")
        .args(["--budget-dollars", "4.0"])
        .output()
        .expect("run extend 3");
    assert!(
        out3.status.success(),
        "{}",
        String::from_utf8_lossy(&out3.stderr)
    );
    let status3 = swarm.status();
    assert!(status3.contains(" / 2.5 min\n"), "{status3}");
    assert!(status3.contains("\nspend\t$0.00 / $4.00\n"), "{status3}");

    let extended3 = swarm.events_named("run_extended");
    assert_eq!(extended3.len(), 3);
    assert_eq!(extended3[1]["ends_at"], json!(initial_ends_at + 90));
    assert_eq!(extended3[1]["budget_dollars"], json!(2.5));
    assert_eq!(extended3[2]["ends_at"], json!(initial_ends_at + 90));
    assert_eq!(extended3[2]["budget_dollars"], json!(4.0));

    assert_eq!(read(&swarm.run.join("config.json")), config_before);
    assert_eq!(read(&swarm.work(1, "pid")), pid_before);
    assert_eq!(swarm.events_named("agent_start").len(), 1);

    std::fs::write(swarm.root.join("spend-1"), "").expect("trigger spend 1");
    wait_for("agent spent 1.50", || {
        swarm.root.join("spent-1").exists() && swarm.status().contains("\nspend\t$1.50 / $4.00\n")
    });
    assert!(swarm.status().starts_with("run\trunning\n"));

    std::fs::write(swarm.root.join("spend-2"), "").expect("trigger spend 2");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "budget");
    assert!(!swarm.run.join("control.sock").exists());
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    assert_eq!(read(&swarm.run.join("config.json")), config_before);

    let final_status = swarm.status();
    assert!(
        final_status.starts_with("run\tended: budget\n"),
        "{final_status}"
    );
    assert!(final_status.contains(" / 2.5 min\n"), "{final_status}");
    assert!(
        final_status.contains("\nspend\t$4.00 / $4.00\n"),
        "{final_status}"
    );

    let long_dir = swarm
        .root
        .join("a-very-long-run-directory-name-exceeding-unix-sun-path-limit");
    std::fs::create_dir_all(&long_dir).expect("create long run dir");
    assert!(
        long_dir
            .join("control.sock")
            .as_os_str()
            .as_encoded_bytes()
            .len()
            >= 108,
        "expected long path >= 108 bytes: {}",
        long_dir.join("control.sock").display()
    );
    let mut long_config = swarm.config.clone();
    long_config["minutes"] = json!(1.0);
    long_config["budget_dollars"] = json!(10.0);
    std::fs::write(long_dir.join("config.json"), long_config.to_string())
        .expect("write long config");
    let _ = std::fs::remove_file(swarm.root.join("ready"));
    let _ = std::fs::remove_file(swarm.root.join("spend-1"));
    let _ = std::fs::remove_file(swarm.root.join("spend-2"));
    let long_child = swarm_command()
        .arg("run")
        .arg(&long_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn long path run");
    wait_for("long path run ready", || {
        swarm.root.join("ready").exists() && long_dir.join("control.sock").exists()
    });
    let long_ext = swarm_command()
        .arg("extend")
        .arg(&long_dir)
        .args(["--add-minutes=0.5", "--budget-dollars=15"])
        .output()
        .expect("extend long path run");
    assert!(
        long_ext.status.success(),
        "{}",
        String::from_utf8_lossy(&long_ext.stderr)
    );
    let long_status = swarm_command()
        .arg("status")
        .arg(&long_dir)
        .output()
        .expect("status long path");
    let long_status_text = String::from_utf8(long_status.stdout).expect("utf8");
    assert!(
        long_status_text.contains(" / 1.5 min\n"),
        "{long_status_text}"
    );
    assert!(
        long_status_text.contains("\nspend\t$0.00 / $15.00\n"),
        "{long_status_text}"
    );
    signal(&long_child, "TERM");
    finished(long_child);
    wait_for("long path run ended", || {
        !long_dir.join("control.sock").exists()
    });

    let concurrent = Swarm::new(&[r#"
touch "$ROOT/ready"
idle"#])
    .with("minutes", json!(1.0));
    let conc_child = concurrent.spawn();
    wait_for("concurrent run ready", || {
        concurrent.root.join("ready").exists() && concurrent.run.join("control.sock").exists()
    });
    let conc_start = concurrent.events_named("start").pop().expect("start event")["ends_at"]
        .as_u64()
        .expect("ends_at");
    let run_a = concurrent.run.clone();
    let run_b = concurrent.run.clone();
    let t1 = std::thread::spawn(move || {
        swarm_command()
            .arg("extend")
            .arg(&run_a)
            .args(["--add-minutes", "0.5"])
            .output()
            .expect("extend thread 1")
    });
    let t2 = std::thread::spawn(move || {
        swarm_command()
            .arg("extend")
            .arg(&run_b)
            .args(["--add-minutes", "0.5"])
            .output()
            .expect("extend thread 2")
    });
    let r1 = t1.join().expect("join 1");
    let r2 = t2.join().expect("join 2");
    assert!(
        r1.status.success(),
        "{}",
        String::from_utf8_lossy(&r1.stderr)
    );
    assert!(
        r2.status.success(),
        "{}",
        String::from_utf8_lossy(&r2.stderr)
    );
    let conc_ext = concurrent.events_named("run_extended");
    assert_eq!(conc_ext.len(), 2);
    assert_eq!(conc_ext[1]["ends_at"], json!(conc_start + 60));
    signal(&conc_child, "TERM");
    finished(conc_child);
    concurrent.wait_end("interrupted");
}

#[test]
fn swarm_extend_rearms_end_warning_and_preserves_finished_agents() {
    let swarm = Swarm::new(&[
        r#"
touch "$ROOT/a1-ready"
idle"#,
        "exit 0",
        "echo crash >&2; exit 1",
    ])
    .with("minutes", json!(0.51))
    .with("end_warning_minutes", json!(0.5))
    .with("continue_minutes_min", json!(0.6))
    .with("restarts_max", json!(2))
    .with("continue_wait_seconds", json!(60));

    let child = swarm.spawn();
    wait_for(
        "initial end_warning, agent 2 finished, agent 3 waiting restart",
        || {
            swarm.root.join("a1-ready").exists()
                && swarm.events_named("end_warning").len() == 1
                && swarm
                    .events_named("agent_exit")
                    .iter()
                    .any(|e| e["agent"] == 2 && e["then"] == "finished")
                && swarm
                    .events_named("agent_exit")
                    .iter()
                    .any(|e| e["agent"] == 3 && e["then"] == "restart")
        },
    );

    let a2_inbox_before = inbox_names(&swarm, 2);

    let budget_only = swarm
        .command("extend")
        .args(["--budget-dollars", "20.0"])
        .output()
        .expect("budget-only extend");
    assert!(
        budget_only.status.success(),
        "{}",
        String::from_utf8_lossy(&budget_only.stderr)
    );
    assert_eq!(swarm.events_named("end_warning").len(), 1);
    assert!(
        !inbox_names(&swarm, 1)
            .iter()
            .any(|name| name.ends_with("-run_extended.md")),
        "budget-only extend must not emit run_extended notice"
    );

    let inside_warning = swarm
        .command("extend")
        .args(["--add-minutes", "0.00001"])
        .output()
        .expect("inside-warning extend");
    assert!(
        inside_warning.status.success(),
        "{}",
        String::from_utf8_lossy(&inside_warning.stderr)
    );
    assert_eq!(swarm.events_named("end_warning").len(), 1);
    assert!(
        !inbox_names(&swarm, 1)
            .iter()
            .any(|name| name.ends_with("-run_extended.md")),
        "inside-warning extend must not re-arm or emit notice"
    );

    let past_warning = swarm
        .command("extend")
        .args(["--add-minutes", "1.0"])
        .output()
        .expect("past-warning extend");
    assert!(
        past_warning.status.success(),
        "{}",
        String::from_utf8_lossy(&past_warning.stderr)
    );

    wait_for("run_extended notice in active agent inboxes", || {
        inbox_names(&swarm, 1)
            .iter()
            .any(|name| name.ends_with("-run_extended.md"))
            && inbox_names(&swarm, 3)
                .iter()
                .any(|name| name.ends_with("-run_extended.md"))
    });
    let a1_notice_name = inbox_names(&swarm, 1)
        .into_iter()
        .find(|name| name.ends_with("-run_extended.md"))
        .expect("agent 1 notice");
    let a1_notice = read(&swarm.run.join("agents/1/inbox").join(a1_notice_name));
    assert!(
        a1_notice.starts_with("The run was extended: ")
            && a1_notice.ends_with(" min remain; continue normal work.\n"),
        "{a1_notice:?}"
    );
    assert_eq!(inbox_names(&swarm, 2), a2_inbox_before);
    assert_eq!(
        swarm
            .events_named("agent_start")
            .iter()
            .filter(|e| e["agent"] == 2)
            .count(),
        1,
        "finished agent must never be resurrected"
    );
    assert_eq!(
        swarm
            .events_named("agent_start")
            .iter()
            .filter(|e| e["agent"] == 3)
            .count(),
        1,
        "waiting-restart agent must not wake before crash backoff"
    );
    assert_eq!(swarm.events_named("end_warning").len(), 1);

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");

    let rearm = Swarm::new(&[r#"
touch "$ROOT/ready"
idle"#])
    .with("minutes", json!(0.06))
    .with("end_warning_minutes", json!(0.05));
    let rearm_child = rearm.spawn();
    wait_for("first end_warning", || {
        rearm.root.join("ready").exists() && rearm.events_named("end_warning").len() == 1
    });
    let extend_out = rearm
        .command("extend")
        .args(["--add-minutes", "0.03"])
        .output()
        .expect("rearm extend");
    assert!(
        extend_out.status.success(),
        "{}",
        String::from_utf8_lossy(&extend_out.stderr)
    );
    wait_for("second end_warning after re-arm", || {
        rearm.events_named("end_warning").len() == 2
    });
    signal(&rearm_child, "TERM");
    finished(rearm_child);
    rearm.wait_end("interrupted");

    let wake = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
    await test -e "$ROOT/allow-exit"
    exit 0
fi
touch "$ROOT/woken"
idle"#])
    .with("minutes", json!(0.51))
    .with("end_warning_minutes", json!(0.5))
    .with("continue_minutes_min", json!(0.0))
    .with("continue_wait_seconds", json!(60));
    let wake_child = wake.spawn();
    wait_for("wake initial end_warning", || {
        wake.events_named("end_warning").len() == 1
    });
    std::fs::write(wake.root.join("allow-exit"), "").expect("allow exit");
    wait_for("agent waiting continue", || {
        wake.events_named("agent_exit")
            .iter()
            .any(|e| e["agent"] == 1 && e["then"] == "continue")
    });
    let wake_ext = wake
        .command("extend")
        .args(["--add-minutes", "1.0"])
        .output()
        .expect("wake extend");
    assert!(
        wake_ext.status.success(),
        "{}",
        String::from_utf8_lossy(&wake_ext.stderr)
    );
    wait_for("waiting-continue agent woken by re-arming notice", || {
        wake.root.join("woken").exists()
    });
    signal(&wake_child, "TERM");
    finished(wake_child);
    wake.wait_end("interrupted");
}

#[test]
fn swarm_extend_control_socket_is_isolated_from_bwrap_sandbox() {
    let swarm = Swarm::new(&[r#"
if [ -e "$SMENOS_RUN/control.sock" ]; then echo exists; else echo missing; fi > sock_exists
ls -A "$SMENOS_RUN" > run_entries 2>&1 || true
python3 -c '
import os, socket, sys
path = os.path.join(os.environ["SMENOS_RUN"], "control.sock")
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
try:
    s.connect(path)
    print("CONNECTED")
except OSError as e:
    print(f"ERR:{e.errno}")
' > connect_result 2>&1
touch done
idle"#])
    .with("sandbox", json!("bwrap"))
    .with("minutes", json!(1.0));

    let child = swarm.spawn();
    wait_for("sandbox probe done", || swarm.work(1, "done").exists());

    assert!(swarm.run.join("control.sock").exists());
    assert_eq!(read(&swarm.work(1, "sock_exists")).trim(), "missing");
    assert!(
        !read(&swarm.work(1, "run_entries")).contains("control.sock"),
        "{}",
        read(&swarm.work(1, "run_entries"))
    );
    let connect_result = read(&swarm.work(1, "connect_result"));
    assert!(
        connect_result.trim().starts_with("ERR:") && !connect_result.contains("CONNECTED"),
        "{connect_result}"
    );

    let host_extend = swarm
        .command("extend")
        .args(["--add-minutes", "1.0"])
        .output()
        .expect("host extend");
    assert!(
        host_extend.status.success(),
        "{}",
        String::from_utf8_lossy(&host_extend.stderr)
    );
    assert!(swarm.status().contains(" / 2.0 min\n"));

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
}

#[test]
fn swarm_extend_rejects_invalid_args_stopped_run_stale_socket_and_malformed_payloads() {
    let swarm = Swarm::new(&[r#"
touch "$ROOT/ready"
idle"#])
    .with("minutes", json!(1.0))
    .with("budget_dollars", json!(10.0));
    swarm.config_write();

    let missing_run = swarm_command()
        .arg("extend")
        .output()
        .expect("extend no args");
    assert_eq!(missing_run.status.code(), Some(2));

    for bad_args in [
        &[][..],
        &["--unknown", "1"],
        &["extra"],
        &["--add-minutes"],
        &["--budget-dollars"],
        &["--add-minutes", "1", "--add-minutes", "2"],
        &["--budget-dollars", "20", "--budget-dollars", "30"],
        &["--add-minutes", "0"],
        &["--add-minutes", "-5"],
        &["--add-minutes", "NaN"],
        &["--add-minutes", "inf"],
        &["--add-minutes", "1e308"],
        &["--add-minutes", "1e-300"],
        &["--budget-dollars", "0"],
        &["--budget-dollars", "-1"],
        &["--budget-dollars", "NaN"],
        &["--budget-dollars", "inf"],
    ] {
        let stderr = swarm.refuses("extend", bad_args);
        assert!(
            stderr.starts_with("smenos: "),
            "expected typed error for {bad_args:?}, got {stderr:?}"
        );
    }

    let stopped_err = swarm.refuses("extend", &["--add-minutes", "5"]);
    assert!(
        stopped_err.contains("not active")
            && stopped_err.contains("config.json")
            && stopped_err.contains("smenos continue"),
        "{stopped_err}"
    );

    let stale_path = swarm.run.join("control.sock");
    {
        let _listener = with_short_socket_path(&stale_path, |path| {
            std::os::unix::net::UnixListener::bind(path).expect("bind stale socket")
        });
    }
    assert!(stale_path.exists());
    let stale_err = swarm.refuses("extend", &["--add-minutes", "5"]);
    assert!(
        stale_err.contains("not active")
            && stale_err.contains("config.json")
            && stale_err.contains("smenos continue"),
        "{stale_err}"
    );

    let child = swarm.spawn();
    wait_for("run started over stale socket", || {
        swarm.root.join("ready").exists() && stale_path.exists()
    });

    let lower_err = swarm.refuses("extend", &["--budget-dollars", "10.0"]);
    assert!(lower_err.contains("greater than"), "{lower_err}");
    let atomic_err = swarm.refuses("extend", &["--add-minutes", "5", "--budget-dollars", "5.0"]);
    assert!(atomic_err.contains("greater than"), "{atomic_err}");
    assert_eq!(swarm.events_named("run_extended").len(), 0);

    for bad_payload in [
        b"not json\n".as_slice(),
        b"\n",
        b"{\"command\":\"shutdown\"}\n",
        b"{\"command\":\"extend\"}\n",
        b"{\"command\":\"extend\",\"add_minutes\":1,\"extra\":true}\n",
        b"{\"command\":\"extend\",\"add_minutes\":-1}\n",
        b"{\"command\":\"extend\",\"add_minutes\":0}\n",
        b"{\"command\":\"extend\",\"add_minutes\":1e308}\n",
        b"{\"command\":\"extend\",\"budget_dollars\":10.0}\n",
    ] {
        let reply = control_roundtrip(&stale_path, bad_payload);
        assert_eq!(
            reply["status"],
            json!("error"),
            "payload={bad_payload:?} reply={reply}"
        );
        assert!(reply["error"].as_str().is_some_and(|msg| !msg.is_empty()));
    }

    let oversized = format!("{}\n", "x".repeat(8192));
    let oversized_reply = control_roundtrip(&stale_path, oversized.as_bytes());
    assert_eq!(
        oversized_reply["status"],
        json!("error"),
        "{oversized_reply}"
    );

    let empty_stream = with_short_socket_path(&stale_path, |path| {
        std::os::unix::net::UnixStream::connect(path).expect("connect empty")
    });
    drop(empty_stream);

    let ok_out = swarm
        .command("extend")
        .args(["--add-minutes", "1.0", "--budget-dollars", "15.0"])
        .output()
        .expect("valid extend after malformed payloads");
    assert!(
        ok_out.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert_eq!(swarm.events_named("run_extended").len(), 1);

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");

    let symlink_target = swarm.root.join("keep-me");
    std::fs::write(&symlink_target, "precious").expect("write target");
    std::os::unix::fs::symlink(&symlink_target, &stale_path).expect("create symlink");
    let sym_err = swarm.refuses("continue", &[]);
    assert!(sym_err.contains("symlink"), "{sym_err}");
    assert_eq!(read(&symlink_target), "precious");
    std::fs::remove_file(&stale_path).expect("remove symlink");

    let minimal_start_journal = format!(
        "{}\n",
        json!({
            "event": "start",
            "at": 1000,
            "agents": 1,
            "sharing": "folder",
            "sandbox": "none",
            "agent_epochs": [{
                "agent": 1,
                "model": "model-under-test",
                "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
                "input_tokens": 0,
                "cached_input_tokens": 0,
                "output_tokens": 0,
            }],
        })
    );
    std::fs::write(swarm.run.join("journal.jsonl"), minimal_start_journal)
        .expect("write minimal start journal");
    let minimal_status = swarm.status();
    assert!(minimal_status.contains(" / 1.0 min\n"), "{minimal_status}");
    assert!(
        minimal_status.contains("\nspend\t$0.00 / $10.00\n"),
        "{minimal_status}"
    );

    let shutting = Swarm::new(&[r#"
echo "$$" > "$ROOT/agent-pid"
echo gate > answer
submit answer >/dev/null
touch "$ROOT/submitted"
idle"#])
    .with("minutes", json!(1.0));
    let mut shutting_child = shutting.spawn();
    wait_for("gate submission accepted", || {
        shutting.root.join("submitted").exists() && !shutting.events_named("submission").is_empty()
    });
    let agent_pid = read(&shutting.root.join("agent-pid")).trim().to_owned();
    signal(&shutting_child, "TERM");
    exited(&mut shutting_child);
    wait_for("supervisor killed agent in finish", || {
        !Command::new("kill")
            .args(["-0", &agent_pid])
            .stderr(Stdio::null())
            .status()
            .expect("probe agent pid")
            .success()
    });
    let finishing_err = shutting.refuses("extend", &["--add-minutes", "5"]);
    assert!(finishing_err.contains("already ending"), "{finishing_err}");
    assert_eq!(shutting.events_named("run_extended").len(), 0);
    std::fs::write(shutting.package.join("open"), "").expect("release gate judge");
    shutting.wait_end("interrupted");
    wait_for("control socket unlinked after finish", || {
        !shutting.run.join("control.sock").exists()
    });
}

#[test]
fn swarm_extend_adjusts_judge_concurrency_live_up_and_down() {
    let swarm = Swarm::new(&[r#"
echo 'hold a 10' > answer
submit answer > sub1
await test -e "$PACKAGE/started-a"
echo 'hold b 20' > answer
submit answer > sub2
await grep -qx 2 sub2
echo 'hold c 30' > answer
submit answer > sub3
await grep -qx 3 sub3
echo 'hold d 40' > answer
submit answer > sub4
await grep -qx 4 sub4
await test -e "$ROOT/submit-e"
echo 'hold e 50' > answer
submit answer > sub5
await grep -qx 5 sub5
idle"#])
    .with("minutes", json!(1.0))
    .with("budget_dollars", json!(10.0))
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(4));

    let child = swarm.spawn();
    wait_for("four submissions accepted with judge a running", || {
        swarm.package.join("started-a").exists()
            && swarm.events_named("submission").len() == 4
            && swarm.run.join("control.sock").exists()
    });

    assert!(swarm.run.join("judge/1").exists());
    assert!(!swarm.run.join("judge/2").exists());
    assert!(!swarm.package.join("started-b").exists());
    assert!(!swarm.run.join("judge/3").exists());
    assert!(!swarm.package.join("started-c").exists());
    assert!(!swarm.run.join("judge/4").exists());
    assert!(!swarm.package.join("started-d").exists());

    let config_before = read(&swarm.run.join("config.json"));
    let start_event = swarm.events_named("start").pop().expect("start event");
    let initial_ends_at = start_event["ends_at"].as_u64().expect("start ends_at");

    let ramp_up = swarm
        .command("extend")
        .args(["--judge-concurrency", "3"])
        .output()
        .expect("extend judge_concurrency to 3");
    assert!(
        ramp_up.status.success(),
        "{}",
        String::from_utf8_lossy(&ramp_up.stderr)
    );
    let ramp_up_stdout = String::from_utf8_lossy(&ramp_up.stdout);
    assert!(
        ramp_up_stdout.contains("judge_concurrency 3")
            && ramp_up_stdout.contains("config.json")
            && ramp_up_stdout.contains("smenos continue"),
        "{ramp_up_stdout}"
    );

    wait_for("judges b and c running concurrently with a", || {
        swarm.package.join("started-b").exists() && swarm.package.join("started-c").exists()
    });
    assert!(swarm.run.join("judge/1").exists());
    assert!(swarm.run.join("judge/2").exists());
    assert!(swarm.run.join("judge/3").exists());
    assert!(!swarm.run.join("judge/4").exists());
    assert!(!swarm.package.join("started-d").exists());

    let ext1 = swarm.events_named("run_extended");
    assert_eq!(ext1.len(), 1);
    assert_eq!(ext1[0]["ends_at"], json!(initial_ends_at));
    assert_eq!(ext1[0]["budget_dollars"], json!(10.0));
    assert_eq!(ext1[0]["judge_concurrency"], json!(3));

    let mid_status = swarm.status();
    assert!(mid_status.contains(" / 1.0 min\n"), "{mid_status}");
    assert!(
        mid_status.contains("\nspend\t$0.00 / $10.00\n"),
        "{mid_status}"
    );
    assert!(
        mid_status.contains("\nsubmissions\t0 (4 pending)\n"),
        "{mid_status}"
    );
    assert_eq!(read(&swarm.run.join("config.json")), config_before);
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    assert!(
        !inbox_names(&swarm, 1)
            .iter()
            .any(|name| name.ends_with("-run_extended.md")),
        "judge_concurrency-only extend must not emit agent inbox notice"
    );

    std::fs::write(swarm.root.join("submit-e"), "").expect("trigger submission 5");
    wait_for("five submissions accepted", || {
        swarm.events_named("submission").len() == 5
    });

    let ramp_down = swarm
        .command("extend")
        .args(["--judge-concurrency=1"])
        .output()
        .expect("extend judge_concurrency to 1");
    assert!(
        ramp_down.status.success(),
        "{}",
        String::from_utf8_lossy(&ramp_down.stderr)
    );
    let ramp_down_stdout = String::from_utf8_lossy(&ramp_down.stdout);
    assert!(
        ramp_down_stdout.contains("judge_concurrency 1"),
        "{ramp_down_stdout}"
    );
    let ext2 = swarm.events_named("run_extended");
    assert_eq!(ext2.len(), 2);
    assert_eq!(ext2[1]["judge_concurrency"], json!(1));

    std::fs::write(swarm.package.join("open-a"), "").expect("open gate a");
    wait_for("submission 1 finished while b and c keep running", || {
        swarm.run.join("results/1/1.json").exists()
    });
    let sync_after_1 = swarm
        .command("extend")
        .args(["--judge-concurrency", "1"])
        .output()
        .expect("idempotent sync extend after sub 1");
    assert!(
        sync_after_1.status.success(),
        "{}",
        String::from_utf8_lossy(&sync_after_1.stderr)
    );
    assert!(swarm.run.join("judge/2").exists());
    assert!(swarm.run.join("judge/3").exists());
    assert!(!swarm.run.join("results/1/2.json").exists());
    assert!(!swarm.run.join("results/1/3.json").exists());
    assert!(!swarm.run.join("judge/4").exists());
    assert!(!swarm.package.join("started-d").exists());

    std::fs::write(swarm.package.join("open-b"), "").expect("open gate b");
    wait_for("submission 2 finished while c keeps running", || {
        swarm.run.join("results/1/2.json").exists()
    });
    let sync_after_2 = swarm
        .command("extend")
        .args(["--judge-concurrency", "1"])
        .output()
        .expect("idempotent sync extend after sub 2");
    assert!(
        sync_after_2.status.success(),
        "{}",
        String::from_utf8_lossy(&sync_after_2.stderr)
    );
    assert!(swarm.run.join("judge/3").exists());
    assert!(!swarm.run.join("results/1/3.json").exists());
    assert!(!swarm.run.join("judge/4").exists());
    assert!(!swarm.package.join("started-d").exists());

    std::fs::write(swarm.package.join("open-c"), "").expect("open gate c");
    wait_for("submission 3 finished and submission 4 started", || {
        swarm.run.join("results/1/3.json").exists() && swarm.package.join("started-d").exists()
    });
    assert!(swarm.run.join("judge/4").exists());
    assert!(!swarm.run.join("judge/5").exists());
    assert!(!swarm.package.join("started-e").exists());

    std::fs::write(swarm.package.join("open-d"), "").expect("open gate d");
    wait_for("submission 4 finished and submission 5 started", || {
        swarm.run.join("results/1/4.json").exists() && swarm.package.join("started-e").exists()
    });
    std::fs::write(swarm.package.join("open-e"), "").expect("open gate e");
    wait_for("submission 5 finished", || {
        swarm.run.join("results/1/5.json").exists()
    });

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");

    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 10.0));
    assert_eq!(swarm.result("1", 2), valid(2, json!(1), 20.0));
    assert_eq!(swarm.result("1", 3), valid(3, json!(1), 30.0));
    assert_eq!(swarm.result("1", 4), valid(4, json!(1), 40.0));
    assert_eq!(swarm.result("1", 5), valid(5, json!(1), 50.0));
    assert_eq!(read(&swarm.run.join("config.json")), config_before);

    let concurrency_only_journal = format!(
        "{}\n{}\n{}\n",
        json!({
            "event": "start",
            "at": 1000,
            "ends_at": 1120,
            "budget_dollars": 25.0,
            "agents": 1,
            "isolated": false,
            "sandbox": "none",
            "agent_epochs": [{
                "agent": 1,
                "model": "model-under-test",
                "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
                "input_tokens": 0,
                "cached_input_tokens": 0,
                "output_tokens": 0,
            }],
        }),
        json!({
            "event": "run_extended",
            "at": 1010,
            "judge_concurrency": 4,
        }),
        json!({
            "event": "end",
            "at": 1020,
            "reason": "interrupted",
            "spend_dollars": 0.0,
        }),
    );
    std::fs::write(swarm.run.join("journal.jsonl"), concurrency_only_journal)
        .expect("write concurrency-only run_extended journal");
    let compat_status = swarm.status();
    assert!(compat_status.contains(" / 2.0 min\n"), "{compat_status}");
    assert!(
        compat_status.contains("\nspend\t$0.00 / $25.00\n"),
        "{compat_status}"
    );
}

#[test]
fn swarm_extend_judge_concurrency_during_post_deadline_drain() {
    let deadline = Swarm::new(&[r#"
echo "$$" > "$ROOT/agent-pid"
echo 'hold a 1' > answer
submit answer > sub1
echo 'hold b 2' > answer
submit answer > sub2
echo 'hold c 3' > answer
submit answer > sub3
touch "$ROOT/submitted"
idle"#])
    .with("minutes", json!(0.05))
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(3));

    let child = deadline.spawn();
    wait_for("three submissions accepted before deadline", || {
        deadline.root.join("submitted").exists()
            && deadline.events_named("submission").len() == 3
            && deadline.package.join("started-a").exists()
    });
    assert!(deadline.run.join("judge/1").exists());
    assert!(!deadline.run.join("judge/2").exists());
    assert!(!deadline.package.join("started-b").exists());
    assert!(!deadline.run.join("judge/3").exists());
    assert!(!deadline.package.join("started-c").exists());

    let agent_pid = read(&deadline.root.join("agent-pid")).trim().to_owned();
    wait_for("deadline stopped agent and entered drain", || {
        !Command::new("kill")
            .args(["-0", &agent_pid])
            .stderr(Stdio::null())
            .status()
            .expect("probe agent pid")
            .success()
    });

    for bad_during_drain in [
        &["--add-minutes", "5"][..],
        &["--budget-dollars", "20"][..],
        &["--add-minutes", "5", "--judge-concurrency", "2"][..],
        &["--budget-dollars", "20", "--judge-concurrency", "2"][..],
    ] {
        let err = deadline
            .command("extend")
            .args(bad_during_drain)
            .output()
            .expect("run rejected extend during drain");
        assert_eq!(err.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&err.stderr);
        assert!(
            stderr.contains("already ending"),
            "args={bad_during_drain:?} stderr={stderr}"
        );
    }
    assert_eq!(deadline.events_named("run_extended").len(), 0);
    assert!(!deadline.run.join("judge/2").exists());
    assert!(!deadline.package.join("started-b").exists());

    let drain_up = deadline
        .command("extend")
        .args(["--judge-concurrency", "2"])
        .output()
        .expect("ramp up judge_concurrency during drain");
    assert!(
        drain_up.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_up.stderr)
    );
    let drain_stdout = String::from_utf8_lossy(&drain_up.stdout);
    assert!(
        drain_stdout.contains("0.0 min remaining") && drain_stdout.contains("judge_concurrency 2"),
        "{drain_stdout}"
    );

    wait_for(
        "judge b started concurrently during post-deadline drain",
        || deadline.package.join("started-b").exists(),
    );
    assert!(deadline.run.join("judge/1").exists());
    assert!(deadline.run.join("judge/2").exists());
    assert!(!deadline.run.join("judge/3").exists());
    assert!(!deadline.package.join("started-c").exists());
    let drain_ext = deadline.events_named("run_extended");
    assert_eq!(drain_ext.len(), 1);
    assert_eq!(drain_ext[0]["judge_concurrency"], json!(2));

    std::fs::write(deadline.package.join("open-a"), "").expect("open gate a");
    wait_for("judge c took freed drain slot", || {
        deadline.run.join("results/1/1.json").exists()
            && deadline.package.join("started-c").exists()
    });
    std::fs::write(deadline.package.join("open-b"), "").expect("open gate b");
    std::fs::write(deadline.package.join("open-c"), "").expect("open gate c");

    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(deadline.end()["reason"], "time");
    assert_eq!(deadline.result("1", 1), valid(1, json!(1), 1.0));
    assert_eq!(deadline.result("1", 2), valid(2, json!(1), 2.0));
    assert_eq!(deadline.result("1", 3), valid(3, json!(1), 3.0));
    assert!(!deadline.run.join("control.sock").exists());
    assert!(deadline.status().starts_with("run\tended: time\n"));

    let drain_down = Swarm::new(&[r#"
echo "$$" > "$ROOT/agent-pid"
echo 'hold a 1' > answer; submit answer > sub1
echo 'hold b 2' > answer; submit answer > sub2
echo 'hold c 3' > answer; submit answer > sub3
echo 'hold d 4' > answer; submit answer > sub4
await test -e "$PACKAGE/started-a"
await test -e "$PACKAGE/started-b"
await test -e "$PACKAGE/started-c"
printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
idle"#])
    .with("minutes", json!(1.0))
    .with("budget_dollars", json!(1.0))
    .with("judge_concurrency", json!(3))
    .with("max_pending_per_agent", json!(4));

    let down_child = drain_down.spawn();
    wait_for("three judges active and four accepted", || {
        drain_down.package.join("started-a").exists()
            && drain_down.package.join("started-b").exists()
            && drain_down.package.join("started-c").exists()
            && drain_down.events_named("submission").len() == 4
    });
    let down_pid = read(&drain_down.root.join("agent-pid")).trim().to_owned();
    wait_for("budget stopped agent and entered drain", || {
        !Command::new("kill")
            .args(["-0", &down_pid])
            .stderr(Stdio::null())
            .status()
            .expect("probe agent pid")
            .success()
    });
    assert!(!drain_down.run.join("judge/4").exists());

    let lower = drain_down
        .command("extend")
        .args(["--judge-concurrency", "1"])
        .output()
        .expect("lower judge_concurrency during drain");
    assert!(
        lower.status.success(),
        "{}",
        String::from_utf8_lossy(&lower.stderr)
    );
    std::fs::write(drain_down.package.join("open-a"), "").expect("open a");
    wait_for("sub 1 done", || {
        drain_down.run.join("results/1/1.json").exists()
    });
    let sync_drain_1 = drain_down
        .command("extend")
        .args(["--judge-concurrency", "1"])
        .output()
        .expect("sync extend after drain sub 1");
    assert!(
        sync_drain_1.status.success(),
        "{}",
        String::from_utf8_lossy(&sync_drain_1.stderr)
    );
    assert!(drain_down.run.join("judge/2").exists());
    assert!(drain_down.run.join("judge/3").exists());
    assert!(!drain_down.run.join("judge/4").exists());
    assert!(!drain_down.package.join("started-d").exists());

    std::fs::write(drain_down.package.join("open-b"), "").expect("open b");
    wait_for("sub 2 done", || {
        drain_down.run.join("results/1/2.json").exists()
    });
    let sync_drain_2 = drain_down
        .command("extend")
        .args(["--judge-concurrency", "1"])
        .output()
        .expect("sync extend after drain sub 2");
    assert!(
        sync_drain_2.status.success(),
        "{}",
        String::from_utf8_lossy(&sync_drain_2.stderr)
    );
    assert!(drain_down.run.join("judge/3").exists());
    assert!(!drain_down.run.join("judge/4").exists());
    assert!(!drain_down.package.join("started-d").exists());

    std::fs::write(drain_down.package.join("open-c"), "").expect("open c");
    wait_for("sub 3 done and sub 4 started", || {
        drain_down.run.join("results/1/3.json").exists()
            && drain_down.package.join("started-d").exists()
    });
    std::fs::write(drain_down.package.join("open-d"), "").expect("open d");

    let down_out = finished(down_child);
    assert!(
        down_out.status.success(),
        "{}",
        String::from_utf8_lossy(&down_out.stderr)
    );
    assert_eq!(drain_down.end()["reason"], "budget");
    assert_eq!(drain_down.result("1", 1), valid(1, json!(1), 1.0));
    assert_eq!(drain_down.result("1", 2), valid(2, json!(1), 2.0));
    assert_eq!(drain_down.result("1", 3), valid(3, json!(1), 3.0));
    assert_eq!(drain_down.result("1", 4), valid(4, json!(1), 4.0));
}

#[test]
fn swarm_extend_judge_concurrency_rejects_invalid_inputs_and_applies_to_current_part_only() {
    let swarm = Swarm::new(&[r#"
if [ ! -e "$ROOT/part2" ]; then
    touch "$ROOT/ready"
    idle
fi
echo 'hold x 1' > answer; submit answer > sub_x
echo 'hold y 2' > answer; submit answer > sub_y
touch "$ROOT/part2-submitted"
idle"#])
    .with("minutes", json!(1.0))
    .with("budget_dollars", json!(10.0))
    .with("judge_concurrency", json!(1));
    swarm.config_write();

    for bad_args in [
        &["--judge-concurrency"][..],
        &["--judge-concurrency="],
        &["--judge-concurrency", "0"],
        &["--judge-concurrency=0"],
        &["--judge-concurrency", "-1"],
        &["--judge-concurrency", "+2"],
        &["--judge-concurrency", "1.5"],
        &["--judge-concurrency", "abc"],
        &["--judge-concurrency", "4294967296"],
        &["--judge-concurrency", "2", "--judge-concurrency", "3"],
        &["--judge-concurrency=2", "--judge-concurrency=3"],
    ] {
        let stderr = swarm.refuses("extend", bad_args);
        assert!(
            stderr.starts_with("smenos: ") && !stderr.contains("unknown flag"),
            "expected typed judge-concurrency error for {bad_args:?}, got {stderr:?}"
        );
    }

    let stopped_err = swarm.refuses("extend", &["--judge-concurrency", "2"]);
    assert!(
        stopped_err.contains("not active")
            && stopped_err.contains("config.json")
            && stopped_err.contains("smenos continue"),
        "{stopped_err}"
    );

    let child = swarm.spawn();
    let sock = swarm.run.join("control.sock");
    wait_for("part 1 ready", || {
        swarm.root.join("ready").exists() && sock.exists()
    });
    let initial_ends_at = swarm.events_named("start").pop().expect("start")["ends_at"]
        .as_u64()
        .expect("ends_at");

    for bad_payload in [
        b"{\"command\":\"extend\",\"judge_concurrency\":0}\n".as_slice(),
        b"{\"command\":\"extend\",\"judge_concurrency\":-1}\n",
        b"{\"command\":\"extend\",\"judge_concurrency\":1.5}\n",
        b"{\"command\":\"extend\",\"judge_concurrency\":\"2\"}\n",
        b"{\"command\":\"extend\",\"judge_concurrency\":4294967296}\n",
        b"{\"command\":\"extend\",\"add_minutes\":1,\"judge_concurrency\":0}\n",
        b"{\"command\":\"extend\",\"judge_concurrency\":3,\"budget_dollars\":5.0}\n",
    ] {
        let reply = control_roundtrip(&sock, bad_payload);
        assert_eq!(
            reply["status"],
            json!("error"),
            "payload={bad_payload:?} reply={reply}"
        );
        assert!(reply["error"].as_str().is_some_and(|msg| !msg.is_empty()));
    }
    assert_eq!(swarm.events_named("run_extended").len(), 0);

    let combined = swarm
        .command("extend")
        .args([
            "--add-minutes",
            "0.5",
            "--budget-dollars",
            "15.0",
            "--judge-concurrency",
            "2",
        ])
        .output()
        .expect("combined extend");
    assert!(
        combined.status.success(),
        "{}",
        String::from_utf8_lossy(&combined.stderr)
    );
    let extended = swarm.events_named("run_extended");
    assert_eq!(extended.len(), 1);
    assert_eq!(extended[0]["ends_at"], json!(initial_ends_at + 30));
    assert_eq!(extended[0]["budget_dollars"], json!(15.0));
    assert_eq!(extended[0]["judge_concurrency"], json!(2));
    let status = swarm.status();
    assert!(status.contains(" / 1.5 min\n"), "{status}");
    assert!(status.contains("\nspend\t$0.00 / $15.00\n"), "{status}");

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");

    std::fs::write(swarm.root.join("part2"), "").expect("mark part 2");
    let child2 = swarm.start("continue");
    wait_for("part 2 submissions accepted with judge x running", || {
        swarm.root.join("part2-submitted").exists()
            && swarm.events_named("submission").len() == 2
            && swarm.package.join("started-x").exists()
    });
    assert!(swarm.run.join("judge/1").exists());
    assert!(!swarm.run.join("judge/2").exists());
    assert!(!swarm.package.join("started-y").exists());

    std::fs::write(swarm.package.join("open-x"), "").expect("open x");
    wait_for("part 2 judge y starts only after x finishes", || {
        swarm.run.join("results/1/1.json").exists() && swarm.package.join("started-y").exists()
    });
    std::fs::write(swarm.package.join("open-y"), "").expect("open y");
    wait_for("part 2 judge y finishes", || {
        swarm.run.join("results/1/2.json").exists()
    });

    signal(&child2, "TERM");
    finished(child2);
    wait_for("part 2 ended", || swarm.events_named("end").len() == 2);
}

#[test]
fn native_allow_host_network_config_validation() {
    let base = Swarm::new(&["exit 1"]);
    let brief = base.brief("scout.md", b"Scout work.\n");

    let top_with_none = Swarm::new(&["exit 1"])
        .with("sandbox", json!("none"))
        .with("allow_host_network", json!(true));
    let error = top_with_none.refused();
    assert!(
        error.contains("allow_host_network: true requires sandbox \"bwrap\""),
        "{error}"
    );
    assert!(!top_with_none.run.join("journal.jsonl").exists());

    let role_with_none = Swarm::new(&["exit 1"]).with("sandbox", json!("none")).with(
        "roles",
        json!([{
            "name": "scout",
            "count": 1,
            "brief": brief,
            "allow_host_network": true,
        }]),
    );
    let error = role_with_none.refused();
    assert!(
        error.contains("role \"scout\": allow_host_network: true requires sandbox \"bwrap\""),
        "{error}"
    );

    let none_explicit_false = Swarm::new(&["exit 1"])
        .with("sandbox", json!("none"))
        .with("allow_host_network", json!(false));
    let none_brief = none_explicit_false.brief("b.md", b"Work.\n");
    let none_explicit_false = none_explicit_false.with(
        "roles",
        json!([{
            "name": "scout",
            "count": 1,
            "brief": none_brief,
            "allow_host_network": false,
        }]),
    );
    none_explicit_false.ended("agents_ended");
    let cfg: Value =
        serde_json::from_str(&read(&none_explicit_false.run.join("agents/1/config.json")))
            .expect("agent config");
    assert_eq!(cfg.get("allow_host_network"), None);
}

#[test]
fn under_bwrap_native_allow_host_network_preserves_proxy_hides_auth_and_isolates_siblings_and_judge()
 {
    use std::io::Write;
    use std::net::TcpListener;

    let loopback = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let loopback_port = loopback.local_addr().expect("loopback addr").port();
    std::thread::spawn(move || {
        for mut stream in loopback.incoming().flatten() {
            let _ = stream.write_all(b"loopback-ok\n");
        }
    });

    let api_server = MockHttpServer::start("proxy-ok", false);
    let test_pid = std::process::id();

    let probe_script = |submit_answer: bool| -> String {
        let submit_block = if submit_answer {
            r#"
echo 7 > answer
num=$(submit answer)
until results | grep -q "^$num	"; do sleep 0.02; done
"#
        } else {
            ""
        };
        format!(
            r#"
python3 - <<'PY'
import json, os, socket

def try_loopback():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(2.0)
    try:
        s.connect(("127.0.0.1", {loopback_port}))
        data = s.recv(64).decode("utf-8", "replace").strip()
        s.close()
        return f"ok:{{data}}"
    except OSError as e:
        s.close()
        return f"err:{{e.errno}}"

def unix_raw(payload):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    s.sendall(payload)
    chunks = []
    while True:
        try:
            data = s.recv(4096)
        except ConnectionResetError:
            break
        if not data:
            break
        chunks.append(data)
    s.close()
    return b"".join(chunks).decode("utf-8", "replace")

def check_write_ro(path):
    try:
        with open(path, "w") as f:
            f.write("x")
        return "writable"
    except OSError:
        return "blocked"

run = os.environ["SMENOS_RUN"]
me = os.environ["SMENOS_AGENT"]
other = "2" if me == "1" else "1"

proxy_post = unix_raw(
    (
        "POST /responses HTTP/1.1\r\n"
        "Host: 127.0.0.1\r\n"
        "Authorization: Bearer spoofed-token\r\n"
        "Content-Type: application/json\r\n"
        "Content-Length: 2\r\n\r\n"
        "{{}}"
    ).encode()
)
proxy_get = unix_raw(b"GET /responses HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")

report = {{
    "loopback": try_loopback(),
    "proxy_post": proxy_post,
    "proxy_get": proxy_get,
    "auth_visible": os.path.exists("$ROOT/auth/auth.json"),
    "host_secret_visible": os.path.exists("$ROOT/host-secret.txt"),
    "sees_journal": os.path.exists(os.path.join(run, "journal.jsonl")),
    "sees_traces": os.path.exists(os.path.join(run, "traces")),
    "sees_control_sock": os.path.exists(os.path.join(run, "control.sock")),
    "sees_other_agent": os.path.exists(os.path.join(run, "agents", other)),
    "root_write": check_write_ro("/forged-root-file"),
    "package_write": check_write_ro("/package/forged"),
    "sees_test_pid": os.path.exists("/proc/{test_pid}"),
}}
with open("report.json", "w") as f:
    json.dump(report, f)
PY
{submit_block}
exit 0
"#,
            loopback_port = loopback_port,
            test_pid = test_pid,
            submit_block = submit_block,
        )
    };

    let judge_cmd = format!(
        r#"python3 - <<'PY'
import json, socket
net_ok = False
try:
    s = socket.create_connection(("127.0.0.1", {loopback_port}), timeout=1.0)
    s.close()
    net_ok = True
except OSError:
    pass
with open("answer") as f:
    val = int(f.read().strip())
if net_ok:
    print(json.dumps({{"valid": False, "notes": "judge escaped unshare-net"}}))
else:
    print(json.dumps({{"valid": True, "measure": val, "notes": "judge-isolated"}}))
PY"#
    );

    let script_with_submit = probe_script(true);
    let script_no_submit = probe_script(false);

    let swarm_a = Swarm::new(&[&script_with_submit, &script_no_submit]);
    std::fs::write(
        swarm_a.root.join("auth/auth.json"),
        json!({
            "access_token": "host-only-secret-token",
            "refresh_token": "host-refresh",
            "client_id": "client-1",
            "expires_at": 4102444800_u64,
        })
        .to_string(),
    )
    .expect("write auth_a");
    std::fs::write(swarm_a.root.join("host-secret.txt"), "do-not-expose\n")
        .expect("write secret_a");
    let brief_net = swarm_a.brief("net.md", b"Role with host network.\n");
    let brief_iso = swarm_a.brief("iso.md", b"Role without host network.\n");
    let swarm_a = swarm_a
        .judge_json(json!({
            "command": judge_cmd,
            "sandbox": "bwrap",
            "objective": { "kind": "single-direction", "direction": "higher" },
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        }))
        .with("sandbox", json!("bwrap"))
        .with("allow_host_network", json!(true))
        .with("continue_minutes_min", json!(999.0))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", api_server.port)),
        )
        .with(
            "roles",
            json!([
                {
                    "name": "net-inherited",
                    "count": 1,
                    "brief": brief_net,
                },
                {
                    "name": "isolated-override",
                    "count": 1,
                    "brief": brief_iso,
                    "allow_host_network": false,
                },
            ]),
        );
    swarm_a.ended("agents_finished");

    for agent in [1, 2] {
        let cfg: Value = serde_json::from_str(&read(
            &swarm_a.run.join(format!("agents/{agent}/config.json")),
        ))
        .expect("agent config");
        assert_eq!(cfg["proxy_socket"], "/run/smenos-proxy.sock");
        assert_eq!(cfg.get("auth_file"), None);
        assert_eq!(cfg.get("auth_base"), None);
        assert_eq!(cfg.get("allow_host_network"), None);
    }

    let report_a1: Value =
        serde_json::from_str(&read(&swarm_a.work(1, "report.json"))).expect("report a1");
    assert_eq!(report_a1["loopback"], "ok:loopback-ok", "{report_a1}");
    assert!(
        report_a1["proxy_post"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 200 OK"),
        "{report_a1}"
    );
    assert!(
        report_a1["proxy_get"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 403 Forbidden"),
        "{report_a1}"
    );
    assert_eq!(report_a1["auth_visible"], false, "{report_a1}");
    assert_eq!(report_a1["host_secret_visible"], false, "{report_a1}");
    assert_eq!(report_a1["sees_journal"], false, "{report_a1}");
    assert_eq!(report_a1["sees_traces"], false, "{report_a1}");
    assert_eq!(report_a1["sees_control_sock"], false, "{report_a1}");
    assert_eq!(report_a1["sees_other_agent"], false, "{report_a1}");
    assert_eq!(report_a1["root_write"], "blocked", "{report_a1}");
    assert_eq!(report_a1["package_write"], "blocked", "{report_a1}");
    assert_eq!(report_a1["sees_test_pid"], false, "{report_a1}");

    let report_a2: Value =
        serde_json::from_str(&read(&swarm_a.work(2, "report.json"))).expect("report a2");
    assert!(
        report_a2["loopback"]
            .as_str()
            .expect("str")
            .starts_with("err:"),
        "{report_a2}"
    );
    assert!(
        report_a2["proxy_post"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 200 OK"),
        "{report_a2}"
    );
    assert_eq!(report_a2["auth_visible"], false, "{report_a2}");

    let judged = swarm_a.result("1", 1);
    assert_eq!(judged["verdict"], "valid", "{judged}");
    assert_eq!(judged["notes"], "judge-isolated", "{judged}");

    let raw_a = api_server.raw_requests();
    assert_eq!(raw_a.len(), 2);
    for req in &raw_a {
        assert_eq!(
            req.1.get("authorization").map(String::as_str),
            Some("Bearer host-only-secret-token")
        );
    }

    let swarm_b = Swarm::new(&[&script_no_submit, &script_no_submit]);
    std::fs::write(
        swarm_b.root.join("auth/auth.json"),
        json!({
            "access_token": "host-only-secret-b",
            "refresh_token": "host-refresh-b",
            "client_id": "client-b",
            "expires_at": 4102444800_u64,
        })
        .to_string(),
    )
    .expect("write auth_b");
    std::fs::write(swarm_b.root.join("host-secret.txt"), "do-not-expose\n")
        .expect("write secret_b");
    let brief_b1 = swarm_b.brief("optin.md", b"Role opting into host network.\n");
    let brief_b2 = swarm_b.brief("default.md", b"Role with default isolated network.\n");
    let swarm_b = swarm_b
        .with("sandbox", json!("bwrap"))
        .with("continue_minutes_min", json!(999.0))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", api_server.port)),
        )
        .with(
            "roles",
            json!([
                {
                    "name": "net-optin",
                    "count": 1,
                    "brief": brief_b1,
                    "allow_host_network": true,
                },
                {
                    "name": "default-isolated",
                    "count": 1,
                    "brief": brief_b2,
                },
            ]),
        );
    swarm_b.ended("agents_finished");

    let report_b1: Value =
        serde_json::from_str(&read(&swarm_b.work(1, "report.json"))).expect("report b1");
    assert_eq!(report_b1["loopback"], "ok:loopback-ok", "{report_b1}");
    assert!(
        report_b1["proxy_post"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 200 OK"),
        "{report_b1}"
    );
    assert_eq!(report_b1["auth_visible"], false, "{report_b1}");

    let report_b2: Value =
        serde_json::from_str(&read(&swarm_b.work(2, "report.json"))).expect("report b2");
    assert!(
        report_b2["loopback"]
            .as_str()
            .expect("str")
            .starts_with("err:"),
        "{report_b2}"
    );
    assert!(
        report_b2["proxy_post"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 200 OK"),
        "{report_b2}"
    );
    assert_eq!(report_b2["auth_visible"], false, "{report_b2}");

    let swarm_c = Swarm::new(&[&script_no_submit]);
    std::fs::write(
        swarm_c.root.join("auth/auth.json"),
        json!({
            "access_token": "host-only-secret-c",
            "refresh_token": "host-refresh-c",
            "client_id": "client-c",
            "expires_at": 4102444800_u64,
        })
        .to_string(),
    )
    .expect("write auth_c");
    std::fs::write(swarm_c.root.join("host-secret.txt"), "do-not-expose\n")
        .expect("write secret_c");
    let swarm_c = swarm_c
        .with("sandbox", json!("bwrap"))
        .with("allow_host_network", json!(true))
        .with("continue_minutes_min", json!(999.0))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", api_server.port)),
        );
    swarm_c.ended("agents_finished");

    let report_c: Value =
        serde_json::from_str(&read(&swarm_c.work(1, "report.json"))).expect("report c");
    assert_eq!(report_c["loopback"], "ok:loopback-ok", "{report_c}");
    assert!(
        report_c["proxy_post"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 200 OK"),
        "{report_c}"
    );
    assert_eq!(report_c["auth_visible"], false, "{report_c}");
}

#[test]
fn real_agent_under_bwrap_allow_host_network_opens_no_tcp_listener_and_uses_unix_proxy() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let agent_binary = Path::new(env!("CARGO_BIN_EXE_smenos"))
        .parent()
        .expect("smenos binary directory")
        .join("agent");
    assert!(
        agent_binary.is_file(),
        "real agent binary missing at {}",
        agent_binary.display()
    );

    let loopback = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let loopback_port = loopback.local_addr().expect("loopback addr").port();
    std::thread::spawn(move || {
        for mut stream in loopback.incoming().flatten() {
            let _ = stream.write_all(b"loopback-ok\n");
        }
    });

    let swarm = Swarm::new(&["exit 1"]);
    let auth_path = swarm.root.join("auth/auth.json");
    std::fs::write(
        &auth_path,
        json!({
            "access_token": "real-agent-host-token",
            "refresh_token": "real-agent-refresh",
            "client_id": "real-agent-client",
            "expires_at": 4102444800_u64,
        })
        .to_string(),
    )
    .expect("write auth");

    let probe_cmd = format!(
        r#"python3 - <<'PY'
import glob, json, os, socket

def try_loopback():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(2.0)
    try:
        s.connect(("127.0.0.1", {loopback_port}))
        data = s.recv(64).decode("utf-8", "replace").strip()
        s.close()
        return f"ok:{{data}}"
    except OSError as e:
        s.close()
        return f"err:{{e.errno}}"

sandbox_inodes = set()
for link in glob.glob("/proc/[0-9]*/fd/*"):
    try:
        target = os.readlink(link)
    except OSError:
        continue
    if target.startswith("socket:[") and target.endswith("]"):
        sandbox_inodes.add(target[8:-1])

tcp_listeners = []
tcp_sockets = []
for table in ("/proc/net/tcp", "/proc/net/tcp6"):
    if not os.path.exists(table):
        continue
    with open(table) as f:
        for line in f.readlines()[1:]:
            parts = line.split()
            if len(parts) < 10:
                continue
            local_addr, state, inode = parts[1], parts[3], parts[9]
            if inode in sandbox_inodes:
                entry = f"{{table}}:{{local_addr}}:{{state}}"
                tcp_sockets.append(entry)
                if state == "0A":
                    tcp_listeners.append(entry)

report = {{
    "loopback": try_loopback(),
    "tcp_listeners": tcp_listeners,
    "tcp_sockets": tcp_sockets,
    "auth_visible": os.path.exists({auth_path:?}),
}}
with open("agent_net_report.json", "w") as f:
    json.dump(report, f)
print("probe-complete")
PY"#,
        loopback_port = loopback_port,
        auth_path = auth_path.display().to_string(),
    );

    let sse_turn_1 = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_1",
                "name": "bash",
                "arguments": json!({ "command": probe_cmd }).to_string(),
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 100,
                    "input_tokens_details": { "cached_tokens": 20 },
                    "output_tokens": 15,
                }
            }
        })
    );
    let sse_turn_2 = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "message",
                "id": "msg_1",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Done with direct unix proxy." }],
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 120,
                    "input_tokens_details": { "cached_tokens": 40 },
                    "output_tokens": 10,
                }
            }
        })
    );

    let model_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock model server");
    let model_port = model_listener.local_addr().expect("model addr").port();
    let seen_requests = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let seen_bg = Arc::clone(&seen_requests);
    let replies = vec![sse_turn_1, sse_turn_2];
    std::thread::spawn(move || {
        for (stream, sse_body) in model_listener.incoming().flatten().zip(replies) {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0_usize;
            let mut auth_header = None;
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
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap_or(0);
                    } else if name.eq_ignore_ascii_case("authorization") {
                        auth_header = Some(value.trim().to_owned());
                    }
                }
            }
            if content_length > 0 {
                let mut discard = vec![0_u8; content_length];
                let _ = reader.read_exact(&mut discard);
            }
            seen_bg
                .lock()
                .expect("lock seen")
                .push((req_line.trim().to_owned(), auth_header));
            let mut writer = stream;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            let _ = writer.write_all(response.as_bytes());
            let _ = writer.flush();
        }
    });

    let swarm = swarm
        .with("agent_program", json!(agent_binary))
        .with("sandbox", json!("bwrap"))
        .with("allow_host_network", json!(true))
        .with("continue_minutes_min", json!(999.0))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{model_port}/v1")),
        )
        .with("bash_timeout_seconds", json!(30))
        .with("bash_timeout_seconds_max", json!(60))
        .with("bash_output_bytes_max", json!(4096))
        .with("context_window_tokens", json!(100000))
        .with("model_call_seconds_max", json!(30))
        .with("retries", json!(1))
        .with("retry_wait_seconds", json!(1))
        .with("refusals_max", json!(1));
    swarm.ended("agents_finished");

    assert_eq!(
        read(&swarm.run.join("agents/1/result.md")),
        "Done with direct unix proxy."
    );
    let report: Value = serde_json::from_str(&read(&swarm.work(1, "agent_net_report.json")))
        .expect("agent_net_report.json");
    assert_eq!(report["loopback"], "ok:loopback-ok", "{report}");
    assert_eq!(report["auth_visible"], false, "{report}");
    assert_eq!(
        report["tcp_listeners"],
        json!([]),
        "real agent must not open any TCP listening socket on host loopback: {report}"
    );
    assert_eq!(
        report["tcp_sockets"],
        json!([]),
        "real agent must not hold any TCP socket when using unix proxy_socket: {report}"
    );

    let requests = seen_requests.lock().expect("lock seen");
    assert_eq!(requests.len(), 2, "{requests:?}");
    for (line, auth) in requests.iter() {
        assert_eq!(line, "POST /v1/responses HTTP/1.1");
        assert_eq!(auth.as_deref(), Some("Bearer real-agent-host-token"));
    }
}

#[test]
fn continue_message_rejects_empty_or_whitespace() {
    for value in [json!(""), json!("   \n\t ")] {
        let error = Swarm::new(&["exit 1"])
            .with("continue_message", value)
            .refused();
        assert!(
            error.contains("continue_message is empty; give a non-empty message or omit it"),
            "{error}"
        );
    }
}

#[test]
fn continue_message_customizes_continuation_inbox_notices() {
    let custom_no_newline = "Review open claims and pick the next highest-value task.";
    let custom_normalized = "Review open claims and pick the next highest-value task.\n";

    let script = r#"
echo start >> starts
n=$(wc -l < starts)
if ls "$session"/inbox/*-continue.md >/dev/null 2>&1; then
  cat "$session"/inbox/*-continue.md > "continue-$n"
  rm "$session"/inbox/*-continue.md
fi
if ls "$session"/inbox/*-continues.md >/dev/null 2>&1; then
  cat "$session"/inbox/*-continues.md > "continues-$n"
  rm "$session"/inbox/*-continues.md
fi
case "$n" in
  1) exit 0 ;;
  2) exit 1 ;;
  3) exit 1 ;;
  4) exit 1 ;;
  *) exit 1 ;;
esac
"#;

    let swarm = Swarm::new(&[script]);
    let principle = swarm.brief("principle.md", b"First principle.\n");
    let swarm = swarm
        .with("operating_principle", json!(&principle))
        .with("continue_message", json!(custom_no_newline));
    swarm.ended("agents_ended");

    assert_eq!(read(&swarm.work(1, "continue-2")), custom_normalized);
    let agent_config: Value = serde_json::from_str(&read(&swarm.run.join("agents/1/config.json")))
        .expect("agent config.json");
    assert!(
        agent_config.get("continue_message").is_none(),
        "continue_message must not be forwarded to agent config: {agent_config}"
    );

    let swarm = swarm.with("continue_message", json!(custom_normalized));
    swarm.continued("agents_ended");
    assert_eq!(read(&swarm.work(1, "continues-3")), custom_normalized);

    std::fs::write(&principle, "Second principle.\n").expect("update operating principle");
    swarm.continued("agents_ended");
    let expected_task_changed = format!(
        "The run continues. Your task instructions in $SMENOS_SESSION/task.md changed; read $SMENOS_SESSION/task.md before your next step.\n{custom_normalized}"
    );
    assert_eq!(read(&swarm.work(1, "continues-4")), expected_task_changed);

    let backoff_script = r#"
echo start >> starts
n=$(wc -l < starts)
if ls "$session"/inbox/*-continue.md >/dev/null 2>&1; then
  cat "$session"/inbox/*-continue.md > "continue-$n"
  rm "$session"/inbox/*-continue.md
fi
case "$n" in
  1) exit 0 ;;
  2) exit 1 ;;
  *) exit 1 ;;
esac
"#;
    let backoff_swarm = Swarm::new(&[backoff_script])
        .with("continue_wait_seconds", json!(1))
        .with("continue_message", json!(custom_no_newline));
    backoff_swarm.ended("agents_ended");
    let expected_backoff = format!(
        "The run continues. Do not end your turn just to wait, poll, or reset context (ending a turn does not reset $SMENOS_SESSION/transcript.json); pick concrete work consistent with your role and work in work/.\n{custom_normalized}"
    );
    assert_eq!(read(&backoff_swarm.work(1, "continue-2")), expected_backoff);

    let wake_swarm = Swarm::new(&[r#"
echo start >> starts
n=$(wc -l < starts)
if ls "$session"/inbox/*-continue.md >/dev/null 2>&1; then
  cat "$session"/inbox/*-continue.md > "continue-$n"
  rm "$session"/inbox/*-continue.md
fi
case "$n" in
  1)
    echo "hold wake 1" > answer
    submit answer >/dev/null
    exit 0
    ;;
  2)
    touch "$ROOT/agent1_woken"
    exit 1
    ;;
  *) exit 1 ;;
esac
"#])
    .with("continue_wait_seconds", json!(60))
    .with("continue_message", json!(custom_no_newline));

    let child = wake_swarm.spawn();
    wait_for("agent 1 enters backoff wait", || {
        wake_swarm.package.join("started-wake").exists()
            && wake_swarm
                .events_named("agent_exit")
                .iter()
                .any(|event| event["agent"] == 1 && event["exit"] == 0)
    });
    std::fs::write(wake_swarm.package.join("open-wake"), "").expect("release wake judge");
    wait_for("agent 1 woken by inbox", || {
        wake_swarm.root.join("agent1_woken").exists()
    });
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(wake_swarm.end()["reason"], "agents_ended");
    assert_eq!(read(&wake_swarm.work(1, "continue-2")), custom_normalized);
}

#[test]
fn swarm_status_reports_pending_judge_queue_depth_until_drained() {
    let swarm = Swarm::new(&[r#"
echo 5 > answer
submit answer > sub1 || exit 2
await judged 1
echo 'hold a 10' > answer
submit answer > sub2 || exit 2
echo 'hold b 20' > answer
submit answer > sub3 || exit 2
touch "$ROOT/submitted-all"
await test -e "$ROOT/release-agent"
exit 1"#])
    .with("judge_concurrency", json!(1));
    let child = swarm.spawn();
    wait_for("three submissions accepted with two pending", || {
        swarm.root.join("submitted-all").exists()
            && swarm.package.join("started-a").exists()
            && swarm.events_named("submission").len() == 3
            && swarm.events_named("result").len() == 1
    });
    let status_two_pending = swarm.status();
    assert!(
        status_two_pending.contains("\nsubmissions\t1 (2 pending)\n"),
        "{status_two_pending}"
    );
    assert!(
        status_two_pending.contains("\n1\t-\trunning\t1\t$0.00\t1\t1\t5\t"),
        "{status_two_pending}"
    );

    std::fs::write(swarm.package.join("open-a"), "").expect("open gate a");
    wait_for("submission 2 settled and submission 3 judging", || {
        swarm.run.join("results/1/2.json").exists() && swarm.package.join("started-b").exists()
    });
    let status_one_pending = swarm.status();
    assert!(
        status_one_pending.contains("\nsubmissions\t2 (1 pending)\n"),
        "{status_one_pending}"
    );

    std::fs::write(swarm.root.join("release-agent"), "").expect("release agent");
    wait_for("agent exits while submission 3 is still draining", || {
        swarm.events_named("agent_exit").len() == 1
    });
    let status_draining = swarm.status();
    assert!(
        status_draining.starts_with("run\trunning\n"),
        "{status_draining}"
    );
    assert!(
        status_draining.contains("\nsubmissions\t2 (1 pending)\n"),
        "{status_draining}"
    );

    std::fs::write(swarm.package.join("open-b"), "").expect("open gate b");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    let status_final = swarm.status();
    assert!(
        status_final.contains("\nsubmissions\t3\n"),
        "{status_final}"
    );
    assert!(
        !status_final.contains("pending"),
        "settled run must omit pending suffix: {status_final}"
    );

    let limit_swarm = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'limit 7' > answer
  submit answer > sub1 || exit 2
  idle
fi
await judged 1
exit 1"#]);
    std::fs::write(limit_swarm.package.join("judge-limit"), "limit hit\n")
        .expect("set judge limit");
    limit_swarm.ended("judge_usage_limit");
    let status_after_limit = limit_swarm.status();
    assert!(
        status_after_limit.contains("\nsubmissions\t0 (1 pending)\n"),
        "{status_after_limit}"
    );
    std::fs::remove_file(limit_swarm.package.join("judge-limit")).expect("clear judge limit");
    limit_swarm.continued("agents_ended");
    let status_after_continue = limit_swarm.status();
    assert!(
        status_after_continue.contains("\nsubmissions\t1\n"),
        "{status_after_continue}"
    );
    assert!(
        !status_after_continue.contains("pending"),
        "{status_after_continue}"
    );
}

#[test]
fn malformed_submission_events_in_journal_are_rejected_by_status_and_continue() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'limit 7' > answer
  submit answer > sub1 || exit 2
  idle
fi
await judged 1
exit 1"#]);
    std::fs::write(swarm.package.join("judge-limit"), "limit\n").expect("set judge limit");
    swarm.ended("judge_usage_limit");

    let journal_path = swarm.run.join("journal.jsonl");
    let unjudged_journal = read(&journal_path);
    let duplicate_line = format!(
        "{}\n",
        json!({"event": "submission", "at": 1, "number": 1, "agent": 1})
    );
    std::fs::write(&journal_path, format!("{unjudged_journal}{duplicate_line}"))
        .expect("append duplicate unjudged submission");
    let status_dup_unjudged = swarm.refuses("status", &[]);
    assert!(
        status_dup_unjudged.contains("duplicate submission event for number 1"),
        "{status_dup_unjudged}"
    );
    let cont_dup_unjudged = swarm.refuses("continue", &[]);
    assert!(
        cont_dup_unjudged.contains("duplicate submission event for number 1"),
        "{cont_dup_unjudged}"
    );

    std::fs::write(&journal_path, &unjudged_journal).expect("restore journal");
    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear judge limit");
    swarm.continued("agents_ended");

    let settled_journal = read(&journal_path);
    std::fs::write(&journal_path, format!("{settled_journal}{duplicate_line}"))
        .expect("append duplicate settled submission");
    let status_dup_settled = swarm.refuses("status", &[]);
    assert!(
        status_dup_settled.contains("duplicate submission event for number 1"),
        "{status_dup_settled}"
    );
    let cont_dup_settled = swarm.refuses("continue", &[]);
    assert!(
        cont_dup_settled.contains("duplicate submission event for number 1"),
        "{cont_dup_settled}"
    );

    let zero_line = format!(
        "{}\n",
        json!({"event": "submission", "at": 1, "number": 0, "agent": 1})
    );
    std::fs::write(&journal_path, format!("{settled_journal}{zero_line}"))
        .expect("append zero submission");
    let status_zero = swarm.refuses("status", &[]);
    assert!(status_zero.contains("number 0"), "{status_zero}");
    let cont_zero = swarm.refuses("continue", &[]);
    assert!(cont_zero.contains("number 0"), "{cont_zero}");
}

fn real_agent_binary() -> PathBuf {
    let binary = Path::new(env!("CARGO_BIN_EXE_smenos"))
        .parent()
        .expect("smenos binary directory")
        .join("agent");
    assert!(
        binary.is_file(),
        "real agent binary missing at {}",
        binary.display()
    );
    binary
}

fn openai_sse_message(text: &str) -> String {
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
                    "input_tokens": 100,
                    "input_tokens_details": { "cached_tokens": 0 },
                    "output_tokens": 10,
                }
            }
        })
    )
}

fn openai_sse_bash(call_id: &str, command: &str) -> String {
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
                    "input_tokens": 100,
                    "input_tokens_details": { "cached_tokens": 0 },
                    "output_tokens": 10,
                }
            }
        })
    )
}

fn spawn_mock_model_server(
    handler: impl Fn(&Value, usize) -> (u16, &'static str, String) + Send + 'static,
) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock model server");
    let port = listener.local_addr().expect("mock model addr").port();
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen_bg = Arc::clone(&seen);
    std::thread::spawn(move || {
        for (index, stream) in listener.incoming().flatten().enumerate() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0_usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, value)) = trimmed.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body_bytes = vec![0_u8; content_length];
            if content_length > 0 && reader.read_exact(&mut body_bytes).is_err() {
                continue;
            }
            let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            seen_bg.lock().expect("lock seen").push(body.clone());
            let (status, content_type, response_body) = handler(&body, index);
            let reason = match status {
                200 => "OK",
                400 => "Bad Request",
                422 => "Unprocessable Entity",
                500 => "Internal Server Error",
                _ => "Error",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                response_body.len()
            );
            let mut writer = stream;
            let _ = writer.write_all(response.as_bytes());
            let _ = writer.flush();
        }
    });
    (port, seen)
}

fn write_valid_openai_auth(swarm: &Swarm) {
    std::fs::write(
        swarm.root.join("auth/auth.json"),
        json!({
            "access_token": "mock-token",
            "refresh_token": "mock-refresh",
            "client_id": "mock-client",
            "expires_at": 4102444800_u64,
        })
        .to_string(),
    )
    .expect("write auth");
}

fn configure_real_agent(swarm: Swarm, port: u16) -> Swarm {
    swarm
        .with("agent_program", json!(real_agent_binary()))
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
        .with("bash_timeout_seconds", json!(30))
        .with("bash_timeout_seconds_max", json!(60))
        .with("bash_output_bytes_max", json!(4096))
        .with("context_window_tokens", json!(100000))
        .with("model_call_seconds_max", json!(30))
        .with("retries", json!(1))
        .with("retry_wait_seconds", json!(0))
        .with("refusals_max", json!(2))
}

#[test]
fn fresh_transcript_rejection_fails_fast_without_burning_restarts_and_recovers_on_continue() {
    let (port, seen) = spawn_mock_model_server(|body, _| {
        if body["model"].as_str() == Some("bad-model") {
            (
                400,
                "application/json",
                json!({ "error": { "message": "unknown model: bad-model" } }).to_string(),
            )
        } else {
            (200, "text/event-stream", openai_sse_message("Recovered."))
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!("bwrap"))
        .with("model", json!("bad-model"))
        .with("restarts_max", json!(5))
        .with("continue_wait_seconds", json!(60))
        .with("continue_minutes_min", json!(999.0));
    write_valid_openai_auth(&swarm);

    swarm.ended("agents_ended");
    assert_eq!(seen.lock().expect("lock seen").len(), 1);
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    let exits = swarm.events_named("agent_exit");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0]["exit"], 1);
    assert_eq!(exits[0]["then"], "rejected");
    assert!(exits[0].get("window_restarts").is_none());
    assert!(exits[0].get("wait_seconds").is_none());
    let output_line = exits[0]["output_last_line"]
        .as_str()
        .expect("output last line");
    assert!(
        output_line.contains("unknown model: bad-model"),
        "{output_line}"
    );

    let status = swarm.status();
    assert!(status.starts_with("run\tended: agents_ended\n"), "{status}");
    assert!(
        status.contains("1\t-\tended: rejected\t1\t$0.00\t0\t0\t-\t-\t"),
        "{status}"
    );
    assert!(status.contains("unknown model: bad-model"), "{status}");

    let swarm = swarm.with("model", json!("good-model"));
    swarm.continued("agents_finished");
    assert_eq!(seen.lock().expect("lock seen").len(), 2);
    assert_eq!(read(&swarm.run.join("agents/1/result.md")), "Recovered.");
    let continued_status = swarm.status();
    assert!(
        continued_status.starts_with("run\tended: agents_finished\n"),
        "{continued_status}"
    );
    assert!(
        continued_status.ends_with("1\t-\tfinished\t2\t$0.00\t0\t0\t-\t-\t-\n"),
        "{continued_status}"
    );
}

#[test]
fn fresh_transcript_rejection_isolates_failing_agent_and_handles_mid_run_restarted_rejection() {
    let (port, seen) = spawn_mock_model_server(|body, _| {
        if body["model"].as_str() == Some("bad-role-model") {
            (
                422,
                "application/json",
                json!({ "error": { "message": "policy rejected role prompt" } }).to_string(),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_message("Agent 2 done."),
            )
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1", "exit 1"]), port);
    write_valid_openai_auth(&swarm);
    let brief_a = swarm.brief("brief-a.md", b"Role A.\n");
    let brief_b = swarm.brief("brief-b.md", b"Role B.\n");
    let swarm = swarm
        .with("restarts_max", json!(5))
        .with("continue_wait_seconds", json!(60))
        .with("continue_minutes_min", json!(999.0))
        .with(
            "roles",
            json!([
                { "name": "broken", "count": 1, "brief": brief_a, "model": "bad-role-model" },
                { "name": "healthy", "count": 1, "brief": brief_b, "model": "good-role-model" },
            ]),
        );

    swarm.ended("agents_finished");
    assert_eq!(seen.lock().expect("lock seen").len(), 2);
    assert_eq!(
        swarm
            .events_named("agent_start")
            .iter()
            .filter(|event| event["agent"] == 1)
            .count(),
        1
    );
    let agent1_exits: Vec<Value> = swarm
        .events_named("agent_exit")
        .into_iter()
        .filter(|event| event["agent"] == 1)
        .collect();
    assert_eq!(agent1_exits.len(), 1);
    assert_eq!(agent1_exits[0]["then"], "rejected");
    assert_eq!(read(&swarm.run.join("agents/2/result.md")), "Agent 2 done.");
    let status = swarm.status();
    assert!(
        status.contains("1\tbroken\tended: rejected\t1\t$0.00\t0\t0\t-\t-\t"),
        "{status}"
    );
    assert!(
        status.contains("2\thealthy\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{status}"
    );

    swarm.replace(1);
    let swarm = swarm.with(
        "roles",
        json!([
            { "name": "broken", "count": 1, "brief": brief_a, "model": "good-role-model" },
            { "name": "healthy", "count": 1, "brief": brief_b, "model": "good-role-model" },
        ]),
    );
    swarm.continued("agents_finished");
    assert_eq!(read(&swarm.run.join("agents/1/result.md")), "Agent 2 done.");

    let (mid_port, mid_seen) = spawn_mock_model_server(|_, index| match index {
        0 => (
            200,
            "text/event-stream",
            openai_sse_bash("c1", "echo hi > note.txt"),
        ),
        _ => (
            400,
            "application/json",
            json!({ "error": { "message": "persistent refusal" } }).to_string(),
        ),
    });
    let mid_swarm = configure_real_agent(Swarm::new(&["exit 1"]), mid_port)
        .with("restarts_max", json!(5))
        .with("continue_wait_seconds", json!(60))
        .with("continue_minutes_min", json!(999.0));
    write_valid_openai_auth(&mid_swarm);

    mid_swarm.ended("agents_ended");
    let mid_requests = mid_seen.lock().expect("lock seen");
    assert_eq!(mid_requests.len(), 4);
    assert_eq!(
        mid_requests[2]["input"][2]["output"],
        "[agent] the model API rejected the request after this command; its output was omitted from the transcript. Files are untouched; inspect selectively or take a different step."
    );
    assert_eq!(mid_requests[3]["input"].as_array().expect("input").len(), 2);
    assert_eq!(
        mid_requests[3]["input"][1]["content"][0]["text"],
        "[agent] The transcript was started again from the task. Files are untouched."
    );
    drop(mid_requests);
    assert_eq!(mid_swarm.events_named("agent_start").len(), 1);
    let mid_exits = mid_swarm.events_named("agent_exit");
    assert_eq!(mid_exits.len(), 1);
    assert_eq!(mid_exits[0]["then"], "rejected");
    assert!(mid_exits[0].get("window_restarts").is_none());
}

#[test]
fn turn_one_transient_failure_still_restarts_and_stale_rejected_journal_does_not_leak() {
    let (port, seen) = spawn_mock_model_server(|_, index| {
        if index < 2 {
            (
                500,
                "application/json",
                json!({ "error": { "message": "temporary upstream outage" } }).to_string(),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_message("Recovered after 500."),
            )
        }
    });

    let transient = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("retries", json!(0))
        .with("retry_wait_seconds", json!(0))
        .with("restarts_max", json!(2))
        .with("continue_wait_seconds", json!(0))
        .with("continue_minutes_min", json!(999.0));
    write_valid_openai_auth(&transient);

    transient.ended("agents_finished");
    assert_eq!(seen.lock().expect("lock seen").len(), 3);
    assert_eq!(transient.events_named("agent_start").len(), 3);
    let transient_then: Vec<Value> = transient
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        transient_then,
        [
            json!([1, "restart"]),
            json!([1, "restart"]),
            json!([0, "finished"]),
        ]
    );
    assert_eq!(
        read(&transient.run.join("agents/1/result.md")),
        "Recovered after 500."
    );

    let stale = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    printf '{"event":"end","reason":"rejected","error":"bad task","at":1}\n' >> "$session/journal.jsonl"
    echo 'agent: the model API rejected the request: bad task' >&2
    exit 1
    ;;
2|3)
    echo 'transient crash without journal end' >&2
    exit 1
    ;;
*)
    exit 0
    ;;
esac"#])
    .with("restarts_max", json!(2))
    .with("continue_wait_seconds", json!(0))
    .with("continue_minutes_min", json!(999.0));

    stale.ended("agents_ended");
    assert_eq!(stale.events_named("agent_start").len(), 1);
    assert_eq!(stale.events_named("agent_exit")[0]["then"], "rejected");

    stale.continued("agents_finished");
    let part2_exits: Vec<Value> = stale
        .events_named("agent_exit")
        .into_iter()
        .skip(1)
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        part2_exits,
        [
            json!([1, "restart"]),
            json!([1, "restart"]),
            json!([0, "finished"]),
        ]
    );

    let spoofed = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    printf '{"event":"end","reason":"rejected","error":"fake","at":1}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"true","exit":0,"killed":false,"seconds":0,"at":2}\n' >> "$session/journal.jsonl"
    exit 1
    ;;
2)
    printf '{"event":"end","reason":"rejected","error":"wrong code","at":3}\n' >> "$session/journal.jsonl"
    exit 5
    ;;
3)
    printf '{"event":"end","reason":"rejected","error":"partial","at":4}\n{"event":"model"' >> "$session/journal.jsonl"
    exit 1
    ;;
*)
    exit 0
    ;;
esac"#])
    .with("restarts_max", json!(3))
    .with("continue_wait_seconds", json!(0))
    .with("continue_minutes_min", json!(999.0));

    spoofed.ended("agents_finished");
    let spoofed_exits: Vec<Value> = spoofed
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        spoofed_exits,
        [
            json!([1, "restart"]),
            json!([5, "restart"]),
            json!([1, "restart"]),
            json!([0, "finished"]),
        ]
    );

    let pre_read = Swarm::new(&[r#"
printf 'bad-line\n{"event":"end","reason":"rejected","error":"pre-read","at":1}\n' >> "$session/journal.jsonl"
await grep -q '"agent_journal_rejected"' "$SMENOS_RUN/journal.jsonl"
echo 'agent: the model API rejected the request: pre-read' >&2
exit 1"#])
    .with("restarts_max", json!(5))
    .with("continue_wait_seconds", json!(60));

    pre_read.ended("agents_ended");
    assert_eq!(pre_read.events_named("agent_start").len(), 1);
    let pre_read_exits = pre_read.events_named("agent_exit");
    assert_eq!(pre_read_exits.len(), 1);
    assert_eq!(pre_read_exits[0]["then"], "rejected");
}

#[test]
fn fresh_transcript_rejection_adversarial_journal_guards() {
    let unterminated = Swarm::new(&[r#"
printf '{"event":"end","reason":"rejected","error":"stale-unterminated","at":1}' > "$session/journal.jsonl"
exit 1"#])
    .with("restarts_max", json!(0))
    .with("continue_wait_seconds", json!(0));

    unterminated.ended("agents_ended");
    assert_eq!(unterminated.events_named("agent_exit")[0]["then"], "ended");

    let state_dir = unterminated.run.join("agents/1/state");
    std::fs::create_dir_all(&state_dir).expect("create state dir");
    std::fs::write(
        state_dir.join("state.json"),
        r#"{"provider":"openai-responses"}"#,
    )
    .expect("write incomplete state");
    write_valid_openai_auth(&unterminated);
    let unterminated = configure_real_agent(unterminated, 1)
        .with("restarts_max", json!(2))
        .with("continue_wait_seconds", json!(0));
    unterminated.continued("agents_ended");
    let part2_exits: Vec<Value> = unterminated
        .events_named("agent_exit")
        .into_iter()
        .skip(1)
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        part2_exits,
        [
            json!([1, "restart"]),
            json!([1, "restart"]),
            json!([1, "ended"]),
        ]
    );

    let unlinked = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
    printf 'bad-line\n{"event":"end","reason":"rejected","error":"unlinked","at":1}\n' >> "$session/journal.jsonl"
    await grep -q '"agent_journal_rejected"' "$SMENOS_RUN/journal.jsonl"
    rm -f "$session/journal.jsonl"
    exit 1
fi
exit 0"#])
    .with("restarts_max", json!(2))
    .with("continue_wait_seconds", json!(0))
    .with("continue_minutes_min", json!(999.0));

    unlinked.ended("agents_finished");
    let unlinked_exits: Vec<Value> = unlinked
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        unlinked_exits,
        [json!([1, "restart"]), json!([0, "finished"])]
    );

    let truncated = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
    printf 'bad-line\n{"event":"end","reason":"rejected","error":"truncated","at":1}\n' >> "$session/journal.jsonl"
    await grep -q '"agent_journal_rejected"' "$SMENOS_RUN/journal.jsonl"
    : > "$session/journal.jsonl"
    exit 1
fi
exit 0"#])
    .with("restarts_max", json!(2))
    .with("continue_wait_seconds", json!(0))
    .with("continue_minutes_min", json!(999.0));

    truncated.ended("agents_finished");
    let truncated_exits: Vec<Value> = truncated
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        truncated_exits,
        [json!([1, "restart"]), json!([0, "finished"])]
    );
}

#[test]
fn swarm_drain_settles_pending_submissions_without_spawning_workers() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let judge_cmd = r#"set -f; set -- $(cat answer)
if [ -e "$PACKAGE/judge-limit" ]; then
  until [ -e "$PACKAGE/trigger-limit" ]; do sleep 0.02; done
  cat "$PACKAGE/judge-limit" >&2
  exit 3
fi
touch "$PACKAGE/started-$1"
until [ -e "$PACKAGE/open-$1" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":$2,\"notes\":\"ok\"}""#;

    let swarm = Swarm::new(&[r#"
echo start >> starts
echo 'a 10' > answer
submit answer > sub1 || exit 2
echo 'b 5' > answer
submit answer > sub2 || exit 2
idle"#])
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(2))
    .judge_json(json!({
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }));

    std::fs::write(swarm.package.join("judge-limit"), "judge quota exhausted\n")
        .expect("set judge limit");
    let run_child = swarm.spawn();
    wait_for("both submissions accepted and first judge started", || {
        swarm.events_named("submission").len() == 2 && swarm.run.join("judge/1").exists()
    });
    std::fs::write(swarm.package.join("trigger-limit"), "").expect("trigger judge limit");
    let run_out = finished(run_child);
    assert!(
        run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_out.stdout),
        "smenos: the run ended: judge_usage_limit\n"
    );
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");

    let task_before = read(&swarm.run.join("agents/1/task.md"));
    let cfg_before = read(&swarm.run.join("agents/1/config.json"));
    let status_before = swarm.status();
    assert!(
        status_before.starts_with("run\tended: judge_usage_limit\t\"judge quota exhausted\"\n"),
        "{status_before}"
    );
    assert!(
        status_before.contains("\nsubmissions\t0 (2 pending)\n"),
        "{status_before}"
    );

    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear judge limit");
    std::fs::remove_file(swarm.package.join("trigger-limit")).expect("clear trigger");

    let drain_child = swarm
        .command("drain")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start swarm drain");
    let sock = swarm.run.join("control.sock");
    wait_for("drain started first judge and bound control socket", || {
        swarm.package.join("started-a").exists() && sock.exists()
    });
    assert!(!swarm.package.join("started-b").exists());
    assert!(!swarm.run.join("judge/2").exists());

    let status_draining = swarm.status();
    assert!(
        status_draining.starts_with("run\tdraining\n"),
        "{status_draining}"
    );
    assert!(
        status_draining.contains("\nsubmissions\t0 (2 pending)\n"),
        "{status_draining}"
    );
    assert!(
        status_draining.contains("\n1\t-\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{status_draining}"
    );

    for bad_during_drain in [
        &["--add-minutes", "5"][..],
        &["--budget-dollars", "20"][..],
        &["--add-minutes", "5", "--judge-concurrency", "2"][..],
        &["--budget-dollars", "20", "--judge-concurrency", "2"][..],
    ] {
        let err = swarm
            .command("extend")
            .args(bad_during_drain)
            .output()
            .expect("extend during drain");
        assert_eq!(err.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&err.stderr);
        assert!(
            stderr.contains("already ending"),
            "args={bad_during_drain:?} stderr={stderr}"
        );
    }

    let extend_ok = swarm
        .command("extend")
        .args(["--judge-concurrency", "2"])
        .output()
        .expect("extend judge_concurrency during drain");
    assert!(
        extend_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&extend_ok.stderr)
    );
    let extend_stdout = String::from_utf8_lossy(&extend_ok.stdout);
    assert!(
        extend_stdout.contains("0.0 min remaining")
            && extend_stdout.contains("judge_concurrency 2"),
        "{extend_stdout}"
    );

    wait_for("second judge launched concurrently during drain", || {
        swarm.package.join("started-b").exists()
    });
    assert!(swarm.run.join("judge/1").exists());
    assert!(swarm.run.join("judge/2").exists());

    std::fs::write(swarm.package.join("open-a"), "").expect("open a");
    std::fs::write(swarm.package.join("open-b"), "").expect("open b");
    let drain_out = finished(drain_child);
    assert!(
        drain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain_out.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(swarm.last_end()["reason"], "drained");
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    assert_eq!(read(&swarm.run.join("agents/1/task.md")), task_before);
    assert_eq!(read(&swarm.run.join("agents/1/config.json")), cfg_before);
    let has_continues_msg = std::fs::read_dir(swarm.run.join("agents/1/inbox"))
        .expect("read inbox")
        .any(|entry| {
            entry
                .expect("inbox entry")
                .file_name()
                .to_string_lossy()
                .ends_with("-continues.md")
        });
    assert!(
        !has_continues_msg,
        "drain must not send continue inbox messages"
    );
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 10.0));
    assert_eq!(swarm.result("1", 2), valid(2, json!(1), 5.0));
    assert_eq!(read(&swarm.run.join("record/answer")), "b 5\n");
    let status_after = swarm.status();
    assert!(
        status_after.starts_with("run\tended: drained\n"),
        "{status_after}"
    );
    assert!(
        status_after.contains("\nsubmissions\t2\n"),
        "{status_after}"
    );
    assert!(!status_after.contains("pending)"), "{status_after}");
    assert!(!sock.exists());

    let seen_auths: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind judge proxy upstream");
    let port = listener.local_addr().expect("addr").port();
    let seen_bg = Arc::clone(&seen_auths);
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut auth = None;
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
                if let Some((k, v)) = trimmed.split_once(':') {
                    if k.eq_ignore_ascii_case("authorization") {
                        auth = Some(v.trim().to_owned());
                    } else if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_length];
            let _ = reader.read_exact(&mut body);
            seen_bg.lock().expect("seen").push(auth);
            let resp_body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let proxy_judge_cmd = r#"if [ -e /package/judge-limit ]; then
  echo "judge proxy limit" >&2
  exit 3
fi
python3 - <<'PY'
import os, socket, sys
sock = os.environ["SMENOS_PROXY_SOCKET"]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5)
s.connect(sock)
body = b'{"ping":1}'
req = f"POST /chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body
s.sendall(req)
reply = b""
while True:
    chunk = s.recv(4096)
    if not chunk:
        break
    reply += chunk
s.close()
if b"200 OK" not in reply or b'{"ok":true}' not in reply:
    sys.stderr.write(f"unexpected reply: {reply!r}\n")
    sys.exit(2)
print('{"valid":true,"measure":4,"notes":"via proxy"}')
PY"#;

    let proxy_swarm = Swarm::new(&[r#"
echo start >> starts
echo 4 > answer
submit answer > /dev/null || exit 2
idle"#])
    .with("sandbox", json!("bwrap"))
    .judge_json(json!({
        "command": proxy_judge_cmd,
        "sandbox": "bwrap",
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 134217728,
    }));
    let judge_auth_dir = proxy_swarm.root.join("judge-auth");
    std::fs::create_dir_all(&judge_auth_dir).expect("create judge auth dir");
    let judge_auth = judge_auth_dir.join("openrouter.json");
    std::fs::write(&judge_auth, r#"{"api_key":"sk-or-drain-judge-token"}"#)
        .expect("write judge auth");
    let proxy_swarm = proxy_swarm.with(
        "judge_proxy",
        json!({
            "default": {
                "provider": "openrouter",
                "api_base": format!("http://127.0.0.1:{port}/api/v1"),
                "auth_file": judge_auth,
                "timeout_seconds": 30,
            },
        }),
    );

    std::fs::write(proxy_swarm.package.join("judge-limit"), "limit\n").expect("set limit");
    proxy_swarm.ended("judge_usage_limit");
    std::fs::remove_file(proxy_swarm.package.join("judge-limit")).expect("clear limit");
    std::fs::remove_dir_all(proxy_swarm.root.join("auth")).expect("remove agent auth dir");

    let proxy_drain = proxy_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("run proxy drain");
    assert!(
        proxy_drain.status.success(),
        "{}",
        String::from_utf8_lossy(&proxy_drain.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&proxy_drain.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(proxy_swarm.events_named("agent_start").len(), 1);
    assert_eq!(read(&proxy_swarm.work(1, "starts")), "start\n");
    assert_eq!(
        proxy_swarm.result("1", 1),
        json!({
            "number": 1,
            "agent": 1,
            "leg": 1,
            "leg_number": 1,
            "files": ["answer"],
            "verdict": "valid",
            "measure": 4.0,
            "notes": "via proxy",
        })
    );
    let auths = seen_auths.lock().expect("seen auths");
    assert_eq!(auths.len(), 1);
    assert_eq!(auths[0].as_deref(), Some("Bearer sk-or-drain-judge-token"));
}

#[test]
fn swarm_drain_max_submissions_bounds_drain_and_preserves_remaining_for_resume() {
    let judge_cmd = r#"set -f; set -- $(cat answer)
if [ -e "$PACKAGE/judge-limit" ]; then
  until [ -e "$PACKAGE/trigger-limit" ]; do sleep 0.02; done
  cat "$PACKAGE/judge-limit" >&2
  exit 3
fi
echo "$SMENOS_SUBMISSION" >> "$PACKAGE/judged-log"
if [ -e "$PACKAGE/gated" ]; then
  touch "$PACKAGE/started-$1"
  until [ -e "$PACKAGE/open-$1" ]; do sleep 0.02; done
fi
echo "{\"valid\":true,\"measure\":$2,\"notes\":\"ok\"}""#;

    let swarm = Swarm::new(&[r#"
echo start >> starts
echo 'a 30' > answer
submit answer > sub1 || exit 2
echo 'b 20' > answer
submit answer > sub2 || exit 2
echo 'c 10' > answer
submit answer > sub3 || exit 2
idle"#])
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(3))
    .judge_json(json!({
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }));

    std::fs::write(swarm.package.join("judge-limit"), "limit\n").expect("set limit");
    let run_child = swarm.spawn();
    wait_for("three submissions accepted and first judge started", || {
        swarm.events_named("submission").len() == 3 && swarm.run.join("judge/1").exists()
    });
    std::fs::write(swarm.package.join("trigger-limit"), "").expect("trigger limit");
    let run_out = finished(run_child);
    assert!(run_out.status.success());
    assert_eq!(swarm.end()["reason"], "judge_usage_limit");
    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear limit");
    std::fs::remove_file(swarm.package.join("trigger-limit")).expect("clear trigger");

    let drain1 = swarm
        .command("drain")
        .args(["--max-submissions", "1"])
        .stdin(Stdio::null())
        .output()
        .expect("run bounded drain");
    assert!(
        drain1.status.success(),
        "{}",
        String::from_utf8_lossy(&drain1.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain1.stdout),
        "smenos: the run ended: drain_limit\n"
    );
    assert_eq!(swarm.last_end()["reason"], "drain_limit");
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 30.0));
    assert!(!swarm.run.join("results/1/2.json").exists());
    assert!(!swarm.run.join("results/1/3.json").exists());
    assert_eq!(read(&swarm.package.join("judged-log")), "1\n");

    let status_mid = swarm.status();
    assert!(
        status_mid.starts_with("run\tended: drain_limit\n"),
        "{status_mid}"
    );
    assert!(
        status_mid.contains("\nsubmissions\t1 (2 pending)\n"),
        "{status_mid}"
    );

    let drain2 = swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("run second drain");
    assert!(
        drain2.status.success(),
        "{}",
        String::from_utf8_lossy(&drain2.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain2.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(swarm.last_end()["reason"], "drained");
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    assert_eq!(swarm.result("1", 2), valid(2, json!(1), 20.0));
    assert_eq!(swarm.result("1", 3), valid(3, json!(1), 10.0));
    let mut logged: Vec<String> = read(&swarm.package.join("judged-log"))
        .lines()
        .map(str::to_owned)
        .collect();
    logged.sort();
    assert_eq!(logged, vec!["1", "2", "3"]);
    let status_final = swarm.status();
    assert!(
        status_final.starts_with("run\tended: drained\n"),
        "{status_final}"
    );
    assert!(
        status_final.contains("\nsubmissions\t3\n"),
        "{status_final}"
    );
    assert!(!status_final.contains("pending)"), "{status_final}");

    let resume_swarm = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'a 30' > answer
  submit answer > sub1 || exit 2
  echo 'b 20' > answer
  submit answer > sub2 || exit 2
  echo 'c 10' > answer
  submit answer > sub3 || exit 2
  idle
fi
await judged 3
exit 1"#])
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(3))
    .judge_json(json!({
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }));

    std::fs::write(resume_swarm.package.join("judge-limit"), "limit\n").expect("set limit");
    let resume_child = resume_swarm.spawn();
    wait_for("three resume submissions accepted", || {
        resume_swarm.events_named("submission").len() == 3
            && resume_swarm.run.join("judge/1").exists()
    });
    std::fs::write(resume_swarm.package.join("trigger-limit"), "").expect("trigger limit");
    assert!(finished(resume_child).status.success());
    std::fs::remove_file(resume_swarm.package.join("judge-limit")).expect("clear limit");
    std::fs::remove_file(resume_swarm.package.join("trigger-limit")).expect("clear trigger");

    let inline_drain = resume_swarm
        .command("drain")
        .args(["--max-submissions=1"])
        .stdin(Stdio::null())
        .output()
        .expect("run inline bounded drain");
    assert!(
        inline_drain.status.success(),
        "{}",
        String::from_utf8_lossy(&inline_drain.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&inline_drain.stdout),
        "smenos: the run ended: drain_limit\n"
    );
    assert_eq!(resume_swarm.result("1", 1), valid(1, json!(1), 30.0));
    assert!(!resume_swarm.run.join("results/1/2.json").exists());

    std::fs::write(resume_swarm.package.join("gated"), "").expect("enable gates");
    let mut interrupt_drain = resume_swarm
        .command("drain")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start interruptible drain");
    wait_for("submission 2 started in drain", || {
        resume_swarm.package.join("started-b").exists()
    });
    assert!(!resume_swarm.package.join("started-c").exists());

    signal(&interrupt_drain, "TERM");
    let drain_status = exited(&mut interrupt_drain);
    assert_eq!(drain_status.signal(), Some(15));
    wait_for("drain supervisor entered Ending after SIGTERM", || {
        let probe = resume_swarm
            .command("extend")
            .args(["--judge-concurrency", "2"])
            .output()
            .expect("probe extend");
        let stderr = String::from_utf8_lossy(&probe.stderr);
        probe.status.code() == Some(1) && stderr.contains("already ending")
    });
    std::fs::write(resume_swarm.package.join("open-b"), "").expect("open gate b");
    wait_for(
        "interrupted drain finished settling in-flight sub 2",
        || {
            resume_swarm.events_named("end").len() == 3
                && !resume_swarm.run.join("control.sock").exists()
        },
    );
    assert_eq!(resume_swarm.last_end()["reason"], "interrupted");
    assert_eq!(resume_swarm.result("1", 2), valid(2, json!(1), 20.0));
    assert!(!resume_swarm.package.join("started-c").exists());
    assert!(!resume_swarm.run.join("results/1/3.json").exists());
    assert!(
        resume_swarm
            .status()
            .contains("\nsubmissions\t2 (1 pending)\n")
    );

    std::fs::write(resume_swarm.package.join("open-c"), "").expect("open gate c");
    resume_swarm.continued("agents_ended");
    assert_eq!(resume_swarm.result("1", 3), valid(3, json!(1), 10.0));
    assert_eq!(read(&resume_swarm.run.join("record/answer")), "c 10\n");
    assert_eq!(read(&resume_swarm.package.join("judged-log")), "1\n2\n3\n");
    assert!(resume_swarm.status().contains("\nsubmissions\t3\n"));
}

#[test]
fn swarm_drain_zero_pending_and_invalid_args() {
    let missing_run = swarm_command()
        .arg("drain")
        .output()
        .expect("drain without run");
    assert_eq!(missing_run.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&missing_run.stderr).contains("smenos drain <run>"),
        "{}",
        String::from_utf8_lossy(&missing_run.stderr)
    );

    let swarm = Swarm::new(&[r#"
echo start >> starts
printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
touch "$ROOT/ready"
idle"#])
    .with("budget_dollars", json!(1.0));
    swarm.config_write();

    let nonexistent = swarm_command()
        .args([
            "drain",
            &swarm.root.join("does-not-exist").to_string_lossy(),
        ])
        .output()
        .expect("drain nonexistent");
    assert_eq!(nonexistent.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&nonexistent.stderr).starts_with("smenos: "),
        "{}",
        String::from_utf8_lossy(&nonexistent.stderr)
    );

    let uninit = swarm.refuses("drain", &[]);
    assert!(uninit.contains("never ran"), "{uninit}");

    for bad_args in [
        &["--max-submissions"][..],
        &["--max-submissions="],
        &["--max-submissions", "0"],
        &["--max-submissions=0"],
        &["--max-submissions", "-1"],
        &["--max-submissions", "+2"],
        &["--max-submissions", "1.5"],
        &["--max-submissions", "abc"],
        &["--max-submissions", "1", "--max-submissions", "2"],
        &["--max-submissions=1", "--max-submissions=2"],
        &["--unknown", "1"],
        &["extra"],
    ] {
        let stderr = swarm.refuses("drain", bad_args);
        assert!(
            stderr.starts_with("smenos: "),
            "expected typed error for {bad_args:?}, got {stderr:?}"
        );
    }

    let running = Swarm::new(&[r#"
touch "$ROOT/live"
idle"#]);
    let mut live_child = running.spawn();
    wait_for("live run active", || running.root.join("live").exists());
    let locked_err = running.refuses("drain", &[]);
    assert!(locked_err.contains("already running"), "{locked_err}");
    signal(&live_child, "TERM");
    assert_eq!(exited(&mut live_child).signal(), Some(15));
    running.wait_end("interrupted");

    swarm.ended("budget");
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");

    let zero_drain = swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("drain zero pending on budget-capped run");
    assert!(
        zero_drain.status.success(),
        "{}",
        String::from_utf8_lossy(&zero_drain.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&zero_drain.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(swarm.last_end()["reason"], "drained");
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    let status_zero = swarm.status();
    assert!(
        status_zero.starts_with("run\tended: drained\n"),
        "{status_zero}"
    );
    assert!(status_zero.contains("\nsubmissions\t0\n"), "{status_zero}");

    let zero_bounded = swarm
        .command("drain")
        .args(["--max-submissions", "3"])
        .stdin(Stdio::null())
        .output()
        .expect("drain zero pending with max-submissions");
    assert!(
        zero_bounded.status.success(),
        "{}",
        String::from_utf8_lossy(&zero_bounded.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&zero_bounded.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(swarm.last_end()["reason"], "drained");

    let journal_path = swarm.run.join("journal.jsonl");
    let mut lines: Vec<String> = read(&journal_path).lines().map(str::to_owned).collect();
    let dropped_end = lines.pop().expect("last end line");
    assert!(dropped_end.contains("\"event\":\"end\""), "{dropped_end}");
    std::fs::write(&journal_path, format!("{}\n", lines.join("\n")))
        .expect("truncate trailing end event");
    swarm.replace(1);
    assert!(!swarm.run.join("agents/1").exists());

    let reconcile = swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("drain reconciles missing end after replace");
    assert!(
        reconcile.status.success(),
        "{}",
        String::from_utf8_lossy(&reconcile.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&reconcile.stdout),
        "smenos: the run ended: drained\n"
    );
    let ends: Vec<String> = swarm
        .events_named("end")
        .into_iter()
        .map(|event| event["reason"].as_str().expect("reason").to_owned())
        .collect();
    assert_eq!(
        ends.as_slice(),
        ["budget", "drained", "interrupted", "drained"]
    );
    assert!(!swarm.run.join("agents/1").exists());
    assert_eq!(swarm.events_named("agent_start").len(), 1);
}

#[test]
fn typed_judge_failure_reasons_are_recorded_validated_and_surfaced_everywhere() {
    let judge_cmd = r#"
line=$(cat answer)
case "$line" in
    crash)
        echo "crash boom" >&2
        exit 7
        ;;
    timeout)
        sleep 100
        ;;
    *)
        printf '%s\n' "$line"
        ;;
esac
"#;
    let swarm = Swarm::new(&[r#"
submit_and_record() {
    n=$1
    payload=$2
    printf '%s\n' "$payload" > answer
    submit answer > /dev/null || exit 2
    v() { ls "$session"/inbox/*-result-"$n".md; }
    await v
    cat "$session"/inbox/*-result-"$n".md > "verdict-$n"
}

submit_and_record 1 '{"valid":true,"dedup_key":"bug/one","tags":{"severity":"high"},"notes":"real bug"}'
submit_and_record 2 '{"valid":false,"notes":"weak poc"}'
submit_and_record 3 '{"valid":false,"failure_reason":"scientific","notes":"explicit science"}'
submit_and_record 4 '{"valid":false,"failure_reason":"invalid_submission","notes":"missing report"}'
submit_and_record 5 '{"valid":false,"failure_reason":"judge_refusal","notes":"provider refused"}'
submit_and_record 6 'crash'
submit_and_record 7 'not json'
submit_and_record 8 'timeout'
submit_and_record 9 '{"valid":true,"dedup_key":"bug/one","notes":"dup"}'
submit_and_record 10 '{"valid":true,"dedup_key":"bug/two","withdraws":[99],"notes":"bad withdraw"}'
submit_and_record 11 '{"valid":false,"failure_reason":"judge_timeout","withdraws":[1],"notes":"spoofed"}'
submit_and_record 12 '{"valid":false,"failure_reason":"made_up","notes":"bogus"}'
submit_and_record 13 '{"valid":true,"dedup_key":"bug/three","failure_reason":"scientific","withdraws":[1],"notes":"contradictory"}'
submit_and_record 14 '{"valid":true,"dedup_key":"bug/four","failure_reason":null,"notes":"null on valid"}'
submit_and_record 15 '{"valid":false,"failure_reason":42,"notes":"int reason"}'
submit_and_record 16 '{"valid":false,"failure_reason":"duplicate_key","notes":"spoofed duplicate"}'

results > list_results
exit 1
"#])
    .judge_json(json!({
        "command": judge_cmd,
        "objective": { "kind": "catalog" },
        "time_limit_seconds": 1,
        "memory_bytes": 67108864,
    }));

    swarm.ended("agents_ended");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "{r1}");
    assert!(
        r1.get("failure_reason").is_none(),
        "valid result must omit failure_reason: {r1}"
    );
    assert!(!swarm.run.join("results-meta").exists());

    let expected_reasons = [
        (2_u64, "scientific"),
        (3, "scientific"),
        (4, "invalid_submission"),
        (5, "judge_refusal"),
        (6, "judge_error"),
        (7, "judge_error"),
        (8, "judge_timeout"),
        (9, "duplicate_key"),
        (10, "invalid_withdrawal"),
        (11, "judge_error"),
        (12, "judge_error"),
        (13, "judge_error"),
        (14, "judge_error"),
        (15, "judge_error"),
        (16, "judge_error"),
    ];

    let result_events = swarm.events_named("result");
    assert_eq!(result_events.len(), 16);
    assert!(
        result_events[0].get("failure_reason").is_none(),
        "valid journal result event must omit failure_reason: {}",
        result_events[0]
    );

    for (number, reason) in expected_reasons {
        let res = swarm.result("1", number);
        assert_eq!(res["verdict"], "invalid", "result {number}: {res}");
        assert_eq!(
            res["failure_reason"], reason,
            "result {number} json failure_reason: {res}"
        );
        let event = result_events
            .iter()
            .find(|event| event["number"] == number)
            .expect("journal result event");
        assert_eq!(
            event["failure_reason"], reason,
            "result {number} journal failure_reason: {event}"
        );
        let inbox = read(&swarm.work(1, &format!("verdict-{number}")));
        assert!(
            inbox.starts_with(&format!(
                "Submission {number} is invalid ({reason}). Notes: "
            )),
            "result {number} inbox: {inbox}"
        );
    }

    assert!(
        invalid_notes(&swarm.result("1", 11)).contains("failure_reason"),
        "{}",
        swarm.result("1", 11)
    );
    assert!(
        invalid_notes(&swarm.result("1", 12)).contains("failure_reason"),
        "{}",
        swarm.result("1", 12)
    );
    assert!(
        invalid_notes(&swarm.result("1", 13)).contains("failure_reason"),
        "{}",
        swarm.result("1", 13)
    );
    assert!(
        invalid_notes(&swarm.result("1", 14)).contains("failure_reason"),
        "{}",
        swarm.result("1", 14)
    );
    assert!(
        invalid_notes(&swarm.result("1", 15)).contains("failure_reason"),
        "{}",
        swarm.result("1", 15)
    );
    assert!(
        invalid_notes(&swarm.result("1", 16)).contains("failure_reason"),
        "{}",
        swarm.result("1", 16)
    );

    let list_results = read(&swarm.work(1, "list_results"));
    for (number, reason) in expected_reasons {
        let prefix = format!("{number}\tinvalid ({reason})\t-\t-\t");
        assert!(
            list_results.lines().any(|line| line.starts_with(&prefix)),
            "missing `{prefix}` in:\n{list_results}"
        );
    }

    let status = swarm.status();
    assert!(
        status.contains(
            "\nsubmissions\t16 (judge_error=8, duplicate_key=1, invalid_submission=1, invalid_withdrawal=1, judge_refusal=1, judge_timeout=1)\n"
        ),
        "{status}"
    );
    assert!(
        !status.contains("scientific="),
        "scientific invalids must not be listed in non-scientific breakdown: {status}"
    );

    let folder_swarm = Swarm::new(&[r#"
for mode in ok bad bad_submission judge_timeout_a judge_timeout judge_crash; do
    echo "$mode" > answer
    submit answer > /dev/null
done
mkdir -p "$SMENOS_RUN/submit/1/by-hand/nested"
await judged 7
results > listing
exit 1
"#])
    .judge_json(json!({
        "command": r#"m=$(cat answer); case "$m" in ok) echo '{"valid":true,"measure":2,"notes":"ok"}';; bad) echo '{"valid":false,"notes":"wrong"}';; bad_submission) echo '{"valid":false,"failure_reason":"invalid_submission","notes":"missing poc"}';; judge_timeout_a|judge_timeout) sleep 100;; judge_crash) echo "oops" >&2; exit 2;; esac"#,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 1,
        "memory_bytes": 67108864,
    }))
    .with("max_pending_per_agent", json!(7));
    folder_swarm.ended("agents_ended");

    assert_eq!(folder_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(folder_swarm.result("1", 2)["failure_reason"], "scientific");
    assert_eq!(
        folder_swarm.result("1", 3)["failure_reason"],
        "invalid_submission"
    );
    assert_eq!(
        folder_swarm.result("1", 4)["failure_reason"],
        "judge_timeout"
    );
    assert_eq!(
        folder_swarm.result("1", 5)["failure_reason"],
        "judge_timeout"
    );
    assert_eq!(folder_swarm.result("1", 6)["failure_reason"], "judge_error");
    assert_eq!(
        folder_swarm.result("1", 7)["failure_reason"],
        "invalid_submission"
    );

    let listing = read(&folder_swarm.work(1, "listing"));
    assert!(
        listing.contains("7\tinvalid (invalid_submission)\t-\t-\t"),
        "{listing}"
    );
    assert!(
        listing.contains("6\tinvalid (judge_error)\t-\t-\t"),
        "{listing}"
    );
    assert!(
        listing.contains("5\tinvalid (judge_timeout)\t-\t-\t"),
        "{listing}"
    );
    assert!(
        listing.contains("4\tinvalid (judge_timeout)\t-\t-\t"),
        "{listing}"
    );
    assert!(
        listing.contains("3\tinvalid (invalid_submission)\t-\t-\t"),
        "{listing}"
    );
    assert!(
        listing.contains("2\tinvalid (scientific)\t-\t-\t\"wrong\"\n"),
        "{listing}"
    );
    let folder_status = folder_swarm.status();
    assert!(
        folder_status
            .contains("\nsubmissions\t7 (invalid_submission=2, judge_timeout=2, judge_error=1)\n"),
        "{folder_status}"
    );

    std::fs::write(
        folder_swarm.run.join("results/1/8.json"),
        json!({
            "number": 8,
            "agent": 1,
            "leg": 1,
            "leg_number": 8,
            "at": 1,
            "files": ["answer"],
            "verdict": "invalid",
            "notes": "legacy invalid without failure_reason",
        })
        .to_string(),
    )
    .expect("write legacy invalid result");
    let legacy_status = folder_swarm.status();
    assert!(
        legacy_status
            .contains("\nsubmissions\t8 (invalid_submission=2, judge_timeout=2, judge_error=1)\n"),
        "{legacy_status}"
    );

    let mut journal_with_pending = read(&folder_swarm.run.join("journal.jsonl"));
    journal_with_pending.push_str(&format!(
        "{}\n",
        json!({"event": "submission", "at": 2, "number": 9, "agent": 1, "leg": 1, "leg_number": 9})
    ));
    std::fs::write(folder_swarm.run.join("journal.jsonl"), journal_with_pending)
        .expect("append pending submission event");
    let pending_and_failures = folder_swarm.status();
    assert!(
        pending_and_failures.contains(
            "\nsubmissions\t8 (1 pending; invalid_submission=2, judge_timeout=2, judge_error=1)\n"
        ),
        "{pending_and_failures}"
    );

    std::fs::write(
        folder_swarm.run.join("results/1/9.json"),
        json!({
            "number": 9,
            "agent": 1,
            "leg": 1,
            "leg_number": 9,
            "at": 1,
            "files": ["answer"],
            "verdict": "valid",
            "measure": 1.0,
            "failure_reason": "scientific",
            "notes": "corrupt",
        })
        .to_string(),
    )
    .expect("write corrupt valid result");
    let corrupt_err = folder_swarm.refuses("status", &[]);
    assert!(
        corrupt_err.contains("failure_reason"),
        "corrupt valid result with failure_reason must be rejected: {corrupt_err}"
    );
}

#[test]
fn status_detects_crashed_supervisor_while_preserving_live_and_ended_states() {
    let swarm = Swarm::new(&[r#"
echo "$$" > "$ROOT/agent-pid"
now=$(date +%s)
printf '{"event":"model","at":%s,"turn":1,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0,"seconds":1}\n' "$now" >> "$session/journal.jsonl"
echo gate > answer
submit answer > number
exec sleep 100000
"#]);
    swarm.config_write();
    let mut supervisor = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
        .args(["supervise", "run"])
        .arg(&swarm.run)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("start supervisor");
    wait_for("submission accepted and judge gated", || {
        swarm.work(1, "number").exists()
            && read(&swarm.work(1, "number")) == "1\n"
            && swarm.run.join("judge/1/work").exists()
    });

    let live_status = swarm.status();
    assert!(live_status.starts_with("run\trunning\n"), "{live_status}");
    assert!(
        live_status.contains("\nspend\t$1.00 / $10.00\n"),
        "{live_status}"
    );
    assert!(
        live_status.contains("\nsubmissions\t0 (1 pending)\n"),
        "{live_status}"
    );
    assert!(
        live_status.ends_with("1\t-\trunning\t1\t$1.00\t0\t0\t-\t0m\t-\n"),
        "{live_status}"
    );

    signal(&supervisor, "KILL");
    exited(&mut supervisor);
    let killed_agent = Command::new("kill")
        .args(["-s", "KILL", read(&swarm.root.join("agent-pid")).trim()])
        .status()
        .expect("kill agent");
    assert!(killed_agent.success());
    assert!(swarm.events_named("end").is_empty());

    let crashed_status = swarm.status();
    assert!(
        crashed_status.starts_with("run\tcrashed\n"),
        "{crashed_status}"
    );
    assert!(
        crashed_status.contains("\nspend\t$1.00 / $10.00\n"),
        "{crashed_status}"
    );
    assert!(
        crashed_status.contains("\nsubmissions\t0 (1 pending)\n"),
        "{crashed_status}"
    );
    assert!(
        crashed_status.ends_with("1\t-\tstopped\t1\t$1.00\t0\t0\t-\t-\t-\n"),
        "{crashed_status}"
    );

    let mut entries_before: Vec<String> = std::fs::read_dir(&swarm.run)
        .expect("read run dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries_before.sort();
    std::fs::set_permissions(&swarm.run, std::fs::Permissions::from_mode(0o555))
        .expect("make run dir read-only");
    let ro_status = swarm.status();
    std::fs::set_permissions(&swarm.run, std::fs::Permissions::from_mode(0o755))
        .expect("restore run dir permissions");
    assert!(ro_status.starts_with("run\tcrashed\n"), "{ro_status}");
    let mut entries_after: Vec<String> = std::fs::read_dir(&swarm.run)
        .expect("read run dir")
        .map(|entry| {
            entry
                .expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    entries_after.sort();
    assert_eq!(entries_before, entries_after);

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let rewritten: Vec<String> = swarm
        .events()
        .into_iter()
        .map(|mut event| {
            let ts = if event["event"] == "start" {
                event["ends_at"] = json!(now - 540);
                now - 600
            } else {
                now - 540
            };
            event["at"] = json!(ts);
            event.to_string()
        })
        .collect();
    std::fs::write(
        swarm.run.join("journal.jsonl"),
        format!("{}\n", rewritten.join("\n")),
    )
    .expect("rewrite timestamps");
    let frozen_status = swarm.status();
    assert!(
        frozen_status.starts_with("run\tcrashed\n"),
        "{frozen_status}"
    );
    assert!(
        frozen_status.contains("\ntime\t1.0 / 1.0 min\n"),
        "crashed run time must freeze at last event rather than wall clock: {frozen_status}"
    );

    let held_lock = std::fs::File::open(&swarm.run).expect("open run dir");
    held_lock.try_lock().expect("lock run dir");
    let locked_status = swarm.status();
    assert!(
        locked_status.starts_with("run\trunning\n"),
        "held supervisor lock must report running: {locked_status}"
    );
    drop(held_lock);
    assert!(swarm.status().starts_with("run\tcrashed\n"));

    let mut drain_supervisor = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
        .args(["supervise", "drain"])
        .arg(&swarm.run)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("start drain supervisor");
    wait_for("drain started and gated judge", || {
        swarm.events_named("start").len() == 2 && swarm.run.join("judge/1/work").exists()
    });
    let live_drain = swarm.status();
    assert!(live_drain.starts_with("run\tdraining\n"), "{live_drain}");

    signal(&drain_supervisor, "KILL");
    exited(&mut drain_supervisor);
    let crashed_drain = swarm.status();
    assert!(
        crashed_drain.starts_with("run\tcrashed\n"),
        "{crashed_drain}"
    );
    assert!(
        crashed_drain.contains("\nsubmissions\t0 (1 pending)\n"),
        "{crashed_drain}"
    );
    assert!(
        crashed_drain.ends_with("1\t-\tstopped\t1\t$1.00\t0\t0\t-\t-\t-\n"),
        "{crashed_drain}"
    );

    std::fs::write(swarm.package.join("open"), "").expect("open gate");
    let drained = swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("finish drain");
    assert!(
        drained.status.success(),
        "{}",
        String::from_utf8_lossy(&drained.stderr)
    );
    let final_status = swarm.status();
    assert!(
        final_status.starts_with("run\tended: drained\n"),
        "{final_status}"
    );
    assert!(
        final_status.contains("\nsubmissions\t1\n"),
        "{final_status}"
    );
}

#[test]
fn non_scientific_invalid_judgments_forbid_withdraws_and_never_withdraw() {
    let swarm = Swarm::new(&[r#"
for payload in \
    '{"valid":true,"dedup_key":"bug/alpha","notes":"first"}' \
    '{"valid":true,"dedup_key":"bug/beta","notes":"second"}' \
    '{"valid":false,"failure_reason":"judge_refusal","withdraws":[],"notes":"refusal with empty withdraws"}' \
    '{"valid":false,"failure_reason":"invalid_submission","withdraws":[],"notes":"invalid_submission with empty withdraws"}' \
    '{"valid":false,"failure_reason":"judge_refusal","withdraws":[1],"notes":"refusal attempting withdraw"}' \
    '{"valid":false,"failure_reason":"invalid_submission","withdraws":[1],"notes":"invalid_submission attempting withdraw"}' \
    '{"valid":false,"failure_reason":"judge_refusal","withdraws":[999],"notes":"refusal nonexistent withdraw"}' \
    '{"valid":false,"failure_reason":"invalid_submission","withdraws":[999],"notes":"invalid_submission nonexistent withdraw"}' \
    '{"valid":false,"failure_reason":"judge_refusal","withdraws":7,"notes":"refusal malformed withdraws"}' \
    '{"valid":false,"failure_reason":"invalid_submission","withdraws":"bad","notes":"invalid_submission malformed withdraws"}' \
    '{"valid":false,"failure_reason":"scientific","withdraws":[2],"notes":"scientific refutation"}'; do
    printf '%s\n' "$payload" > answer
    s=$(submit answer) || exit 2
    await judged "$s"
done
exit 1
"#])
    .judge_collection();

    swarm.ended("agents_ended");

    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["verdict"], "withdrawn");
    assert_eq!(swarm.result("1", 2)["withdrawn_by"], 11);

    assert_eq!(swarm.result("1", 3)["verdict"], "invalid");
    assert_eq!(swarm.result("1", 3)["failure_reason"], "judge_refusal");
    assert_eq!(swarm.result("1", 4)["verdict"], "invalid");
    assert_eq!(swarm.result("1", 4)["failure_reason"], "invalid_submission");

    for number in 5..=10 {
        let res = swarm.result("1", number);
        assert_eq!(res["verdict"], "invalid", "result {number}: {res}");
        assert_eq!(
            res["failure_reason"], "judge_error",
            "result {number} must be rejected as judge_error, not withdraw or invalid_withdrawal: {res}"
        );
        assert!(
            invalid_notes(&res).contains("withdraws"),
            "result {number} notes should explain withdraws rejection: {res}"
        );
    }

    assert_eq!(swarm.result("1", 11)["verdict"], "invalid");
    assert_eq!(swarm.result("1", 11)["failure_reason"], "scientific");

    let withdrawn_events = swarm.events_named("withdrawn");
    assert_eq!(withdrawn_events.len(), 1, "{withdrawn_events:?}");
    assert_eq!(withdrawn_events[0]["number"], 2);
    assert_eq!(withdrawn_events[0]["withdrawn_by"], 11);
}

#[test]
fn standalone_retract_cancels_unstarted_submissions_and_survives_continue_and_drain() {
    let folder_judge = r#"
printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/judge_log"
n=$(cat answer)
case "$n" in
    hold\ *)
        set -f
        set -- $n
        touch "$PACKAGE/started-$2"
        until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done
        echo "{\"valid\":true,\"measure\":$3,\"notes\":\"ok\"}"
        ;;
    *)
        echo "{\"valid\":true,\"measure\":$n,\"notes\":\"ok\"}"
        ;;
esac
"#;
    let folder_swarm = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    printf 'hold g1 10\n' > answer
    submit answer > sub1 || exit 2
    await test -e "$PACKAGE/started-g1"
    printf 'hold g2 5\n' > answer
    submit answer > sub2 || exit 2
    printf 'hold g3 3\n' > answer
    submit answer > sub3 || exit 2
    retract 2 > retract_out 2> retract_err
    echo $? > retract_code
    if [ "$(cat retract_code)" = "0" ]; then
        r2_inbox() { ls "$session"/inbox/*-retract-2.md; }
        await r2_inbox
        cat "$session"/inbox/*-retract-2.md > retract_inbox
    fi
    touch ready_for_status
    await judged 3
    results > listing
    exit 1
    ;;
*)
    exit 1
    ;;
esac
"#])
    .judge_json(json!({
        "command": folder_judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(2));

    let child = folder_swarm.spawn();
    wait_for(
        "folder agent retracted submission 2 while 1 is judging",
        || folder_swarm.work(1, "ready_for_status").exists(),
    );
    let live_status = folder_swarm.status();
    assert!(
        live_status.contains("\nsubmissions\t1 (2 pending; 1 retracted)\n"),
        "{live_status}"
    );
    std::fs::write(folder_swarm.package.join("open-g1"), "").expect("open g1");
    std::fs::write(folder_swarm.package.join("open-g3"), "").expect("open g3");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(folder_swarm.end()["reason"], "agents_ended");

    assert_eq!(read(&folder_swarm.work(1, "sub1")), "1\n");
    assert_eq!(read(&folder_swarm.work(1, "sub2")), "2\n");
    assert_eq!(read(&folder_swarm.work(1, "sub3")), "3\n");
    assert_eq!(read(&folder_swarm.work(1, "retract_code")), "0\n");
    assert_eq!(
        read(&folder_swarm.work(1, "retract_out")),
        "submission 2 retracted\n"
    );
    assert_eq!(read(&folder_swarm.work(1, "retract_err")), "");
    assert_eq!(
        read(&folder_swarm.work(1, "retract_inbox")),
        "Submission 2 was retracted before judging.\n"
    );
    assert_eq!(read(&folder_swarm.package.join("judge_log")), "1\n3\n");

    let r2 = folder_swarm.result("1", 2);
    assert_eq!(r2["verdict"], "retracted", "{r2}");
    assert_eq!(r2["notes"], "retracted by author before judging", "{r2}");
    for forbidden in [
        "failure_reason",
        "measure",
        "metrics",
        "dedup_key",
        "tags",
        "withdrawn_by",
        "replaced_by",
    ] {
        assert!(
            r2.get(forbidden).is_none(),
            "retracted result must omit {forbidden}: {r2}"
        );
    }
    assert!(!folder_swarm.run.join("results-meta").exists());

    let retracted_events = folder_swarm.events_named("retracted");
    assert_eq!(retracted_events.len(), 1, "{retracted_events:?}");
    assert_eq!(retracted_events[0]["number"], 2);
    assert_eq!(retracted_events[0]["agent"], 1);
    assert!(retracted_events[0].get("replaced_by").is_none());
    let judged_event_numbers: Vec<u64> = folder_swarm
        .events_named("result")
        .iter()
        .map(|event| event["number"].as_u64().expect("result number"))
        .collect();
    assert_eq!(judged_event_numbers, [1, 3]);

    let listing = read(&folder_swarm.work(1, "listing"));
    assert_eq!(
        listing,
        "number\tverdict\tmeasure\trecord\tnotes\n\
         3\tvalid\t3\trecord\t\"ok\"\n\
         2\tretracted\t-\t-\t\"retracted by author before judging\"\n\
         1\tvalid\t10\t-\t\"ok\"\n"
    );

    let final_status = folder_swarm.status();
    assert!(
        final_status.contains("\nsubmissions\t3 (1 retracted)\n"),
        "{final_status}"
    );
    assert!(
        final_status.contains("\nrecord\tresult 3, agent 1, measure 3\n"),
        "{final_status}"
    );
    assert!(
        final_status.contains("\n1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t3\t2\t3\t"),
        "{final_status}"
    );

    let drained = folder_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("drain folder run");
    assert!(
        drained.status.success(),
        "{}",
        String::from_utf8_lossy(&drained.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drained.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(read(&folder_swarm.package.join("judge_log")), "1\n3\n");

    folder_swarm.continued("agents_ended");
    assert_eq!(read(&folder_swarm.package.join("judge_log")), "1\n3\n");

    let limit_judge = r#"
printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/judge_log"
n=$(cat answer)
case "$n" in
    limit\ *)
        set -f
        set -- $n
        touch "$PACKAGE/started-$2"
        until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done
        if [ -e "$PACKAGE/judge-limit" ]; then
            echo "quota reached" >&2
            exit 3
        fi
        echo "{\"valid\":true,\"measure\":$3,\"notes\":\"ok\"}"
        ;;
    *)
        echo "{\"valid\":true,\"measure\":$n,\"notes\":\"ok\"}"
        ;;
esac
"#;
    let limit_swarm = Swarm::new(&[r#"
if [ -e started_once ]; then
    results > list_after_drain
    exit 1
fi
touch started_once
printf 'limit l1 10\n' > answer
submit answer > sub1 || exit 2
await test -e "$PACKAGE/started-l1"
printf '5\n' > answer
submit answer > sub2 || exit 2
printf '3\n' > answer
submit answer > sub3 || exit 2
retract 2 > retract_out 2> retract_err
echo $? > retract_code
if [ "$(cat retract_code)" = "0" ]; then
    r2_inbox() { ls "$session"/inbox/*-retract-2.md; }
    await r2_inbox
    cat "$session"/inbox/*-retract-2.md > retract_inbox
fi
touch ready_for_limit
idle
"#])
    .judge_json(json!({
        "command": limit_judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(2));

    std::fs::write(limit_swarm.package.join("judge-limit"), "limit\n").expect("arm judge limit");
    let limit_child = limit_swarm.spawn();
    wait_for("agent retracted submission 2 before judge limit", || {
        limit_swarm.work(1, "ready_for_limit").exists()
    });
    let limit_live_status = limit_swarm.status();
    assert!(
        limit_live_status.contains("\nsubmissions\t1 (2 pending; 1 retracted)\n"),
        "{limit_live_status}"
    );

    std::fs::write(limit_swarm.package.join("open-l1"), "").expect("open l1");
    let limit_out = finished(limit_child);
    assert!(
        limit_out.status.success(),
        "{}",
        String::from_utf8_lossy(&limit_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&limit_out.stdout),
        "smenos: the run ended: judge_usage_limit\n"
    );

    assert_eq!(read(&limit_swarm.work(1, "retract_code")), "0\n");
    assert_eq!(
        read(&limit_swarm.work(1, "retract_out")),
        "submission 2 retracted\n"
    );
    assert_eq!(read(&limit_swarm.work(1, "retract_err")), "");
    assert_eq!(
        read(&limit_swarm.work(1, "retract_inbox")),
        "Submission 2 was retracted before judging.\n"
    );

    std::fs::remove_file(limit_swarm.package.join("judge-limit")).expect("clear judge limit");
    let limit_drained = limit_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("drain run after judge limit and retract");
    assert!(
        limit_drained.status.success(),
        "{}",
        String::from_utf8_lossy(&limit_drained.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&limit_drained.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(read(&limit_swarm.package.join("judge_log")), "1\n1\n3\n");
    limit_swarm.continued("agents_ended");
    let list_text = read(&limit_swarm.work(1, "list_after_drain"));
    assert!(
        list_text.contains("2\tretracted\t-\t-\t\"retracted by author before judging\"\n"),
        "{list_text}"
    );
}

#[test]
fn submit_replaces_retracts_unstarted_and_keeps_in_flight_across_folder_and_collection() {
    let collection_judge = r#"
printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/judge_log"
line=$(cat answer)
case "$line" in
    hold\ *)
        rest=${line#hold }
        gate=${rest%% *}
        payload=${rest#* }
        touch "$PACKAGE/started-$gate"
        until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
        printf '%s\n' "$payload"
        ;;
    *)
        printf '%s\n' "$line"
        ;;
esac
"#;
    let collection_swarm = Swarm::new(&[r#"
printf 'hold c1 {"valid":true,"dedup_key":"bug/auth","tags":{"severity":"high"},"notes":"v1"}\n' > answer
submit answer > sub1 || exit 2
await test -e "$PACKAGE/started-c1"

printf '{"valid":true,"dedup_key":"bug/reentrancy","tags":{"severity":"high"},"notes":"draft"}\n' > answer
submit answer > sub2 || exit 2

printf '{"valid":true,"dedup_key":"bug/reentrancy","tags":{"severity":"high"},"notes":"fixed"}\n' > answer
submit --replaces 2 answer > sub3 2> err3
echo $? > code3
if [ "$(cat code3)" = "0" ]; then
    r2_inbox() { ls "$session"/inbox/*-retract-2.md; }
    await r2_inbox
    cat "$session"/inbox/*-retract-2.md > inbox_retract_2
fi

printf '{"valid":true,"dedup_key":"bug/oracle","tags":{"severity":"medium"},"notes":"oracle"}\n' > answer
submit --replaces 1 answer > sub4 2> err4
echo $? > code4
if [ "$(cat code4)" = "0" ]; then
    r1_inbox() { ls "$session"/inbox/*-retract-1.md; }
    await r1_inbox
    cat "$session"/inbox/*-retract-1.md > inbox_retract_1
fi

touch ready_open
if [ "$(cat code4)" = "0" ]; then
    res4() { ls "$session"/inbox/*-result-4.md; }
    await res4
fi
results > list_results
exit 1
"#])
    .judge_json(json!({
        "command": collection_judge,
        "objective": { "kind": "catalog" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(2));

    let child = collection_swarm.spawn();
    wait_for("collection agent submitted replacements", || {
        collection_swarm.work(1, "ready_open").exists()
    });
    std::fs::write(collection_swarm.package.join("open-c1"), "").expect("open c1");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(collection_swarm.end()["reason"], "agents_ended");

    assert_eq!(read(&collection_swarm.work(1, "sub1")), "1\n");
    assert_eq!(read(&collection_swarm.work(1, "sub2")), "2\n");
    assert_eq!(read(&collection_swarm.work(1, "code3")), "0\n");
    assert_eq!(read(&collection_swarm.work(1, "sub3")), "3\n");
    assert_eq!(read(&collection_swarm.work(1, "err3")), "");
    assert_eq!(
        read(&collection_swarm.work(1, "inbox_retract_2")),
        "Submission 2 was retracted before judging (replaced by submission 3).\n"
    );

    assert_eq!(read(&collection_swarm.work(1, "code4")), "0\n");
    assert_eq!(read(&collection_swarm.work(1, "sub4")), "4\n");
    let err4 = read(&collection_swarm.work(1, "err4"));
    assert!(
        err4.contains("submission 1 was not retracted: it is already judging"),
        "{err4}"
    );
    assert_eq!(
        read(&collection_swarm.work(1, "inbox_retract_1")),
        "Submission 4 was queued, but submission 1 was not retracted: it is already judging.\n"
    );

    assert_eq!(
        read(&collection_swarm.package.join("judge_log")),
        "1\n3\n4\n"
    );
    assert_eq!(collection_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(collection_swarm.result("1", 1)["dedup_key"], "bug/auth");

    let r2 = collection_swarm.result("1", 2);
    assert_eq!(r2["verdict"], "retracted", "{r2}");
    assert_eq!(r2["replaced_by"], 3, "{r2}");
    assert_eq!(
        r2["notes"], "retracted by author before judging; replaced by submission 3",
        "{r2}"
    );
    assert!(r2.get("dedup_key").is_none(), "{r2}");
    assert!(r2.get("tags").is_none(), "{r2}");
    assert!(r2.get("failure_reason").is_none(), "{r2}");

    assert_eq!(collection_swarm.result("1", 3)["verdict"], "valid");
    assert_eq!(
        collection_swarm.result("1", 3)["dedup_key"],
        "bug/reentrancy"
    );
    assert_eq!(collection_swarm.result("1", 3)["notes"], "fixed");
    assert_eq!(collection_swarm.result("1", 4)["verdict"], "valid");
    assert_eq!(collection_swarm.result("1", 4)["dedup_key"], "bug/oracle");

    let sub_events = collection_swarm.events_named("submission");
    let sub3_event = sub_events
        .iter()
        .find(|event| event["number"] == 3)
        .expect("submission 3 event");
    assert_eq!(sub3_event["replaces"], json!([2]), "{sub3_event}");
    let ret_events = collection_swarm.events_named("retracted");
    assert_eq!(ret_events.len(), 1, "{ret_events:?}");
    assert_eq!(ret_events[0]["number"], 2);
    assert_eq!(ret_events[0]["replaced_by"], 3);

    let list_results = read(&collection_swarm.work(1, "list_results"));
    assert!(
        list_results.contains(
            "2\tretracted\t-\t-\t\"retracted by author before judging; replaced by submission 3\"\n"
        ),
        "{list_results}"
    );

    let status = collection_swarm.status();
    assert!(
        status.contains("\nsubmissions\t4 (1 retracted)\n"),
        "{status}"
    );
    assert!(
        status.contains("\nfindings\t3 (severity: high=2, medium=1)\n"),
        "{status}"
    );
    assert!(
        status.contains("\n1\t-\tended: exit 1 after 0 restarts\t1\t$0.00\t4\t3\t3\t"),
        "{status}"
    );

    let folder_judge = r#"
printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/judge_log"
n=$(cat answer)
case "$n" in
    hold\ *)
        set -f
        set -- $n
        touch "$PACKAGE/started-$2"
        until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done
        echo "{\"valid\":true,\"measure\":$3,\"notes\":\"ok\"}"
        ;;
    *)
        echo "{\"valid\":true,\"measure\":$n,\"notes\":\"ok\"}"
        ;;
esac
"#;
    let folder_swarm = Swarm::new(&[r#"
printf 'hold f1 10\n' > answer
submit answer > sub1 || exit 2
await test -e "$PACKAGE/started-f1"
printf '5\n' > answer
submit answer > sub2 || exit 2
printf '6\n' > answer
submit answer > sub3 || exit 2
printf '2\n' > answer
submit --replaces 2,1 --replaces 3 -- answer > sub4 2> err4
echo $? > code4
touch ready_open
await judged 4
results > listing
exit 1
"#])
    .judge_json(json!({
        "command": folder_judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(3));

    let fchild = folder_swarm.spawn();
    wait_for("folder agent sent multi-replaces", || {
        folder_swarm.work(1, "ready_open").exists()
    });
    std::fs::write(folder_swarm.package.join("open-f1"), "").expect("open f1");
    let fout = finished(fchild);
    assert!(
        fout.status.success(),
        "{}",
        String::from_utf8_lossy(&fout.stderr)
    );
    assert_eq!(folder_swarm.end()["reason"], "agents_ended");

    assert_eq!(read(&folder_swarm.work(1, "code4")), "0\n");
    assert_eq!(read(&folder_swarm.work(1, "sub4")), "4\n");
    let ferr4 = read(&folder_swarm.work(1, "err4"));
    assert!(
        ferr4.contains("submission 1 was not retracted: it is already judging"),
        "{ferr4}"
    );
    assert!(!ferr4.contains("submission 2"), "{ferr4}");
    assert!(!ferr4.contains("submission 3"), "{ferr4}");
    assert_eq!(read(&folder_swarm.package.join("judge_log")), "1\n4\n");
    assert_eq!(folder_swarm.result("1", 2)["verdict"], "retracted");
    assert_eq!(folder_swarm.result("1", 2)["replaced_by"], 4);
    assert_eq!(folder_swarm.result("1", 3)["verdict"], "retracted");
    assert_eq!(folder_swarm.result("1", 3)["replaced_by"], 4);
    assert_eq!(folder_swarm.result("1", 4)["verdict"], "valid");
    assert_eq!(folder_swarm.result("1", 4)["measure"], 2.0);
    let fstatus = folder_swarm.status();
    assert!(
        fstatus.contains("\nsubmissions\t4 (2 retracted)\n"),
        "{fstatus}"
    );
}

#[test]
fn retract_enforces_ownership_rejects_invalid_targets_and_blocks_downstream_use() {
    let judge = r#"
printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/judge_log"
n=$(cat answer)
case "$n" in
    hold\ *)
        set -f
        set -- $n
        touch "$PACKAGE/started-$2"
        until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done
        echo "{\"valid\":true,\"measure\":$3,\"notes\":\"ok\"}"
        ;;
    withdraw\ *)
        set -f
        set -- $n
        echo "{\"valid\":true,\"measure\":$2,\"notes\":\"ok\",\"withdraws\":$3}"
        ;;
    *)
        echo "{\"valid\":true,\"measure\":$n,\"notes\":\"ok\"}"
        ;;
esac
"#;

    let folder_swarm = Swarm::new(&[
        r#"
printf 'hold s1 10\n' > answer
submit answer > sub1 || exit 2
await test -e "$PACKAGE/started-s1"
printf '4\n' > answer
submit answer > sub2 || exit 2
touch queued
await judged 2
exit 1
"#,
        r#"
await test -e queued

retract 2 > r2_out 2> r2_err
echo $? > r2_code
if [ "$(cat r2_code)" = "1" ]; then
    r2_inbox() { ls "$session"/inbox/*-retract-2.md; }
    await r2_inbox
    cat "$session"/inbox/*-retract-2.md > r2_inbox
fi

retract 1 > r1_out 2> r1_err
echo $? > r1_code

SMENOS_AGENT=1 retract 2 > spoof_out 2> spoof_err
echo $? > spoof_code

mkdir -p "$SMENOS_RUN/submit/2/forged_author.retract.tmp"
printf '{"submission":2,"agent":1}\n' > "$SMENOS_RUN/submit/2/forged_author.retract.tmp/request.json"
mv "$SMENOS_RUN/submit/2/forged_author.retract.tmp" "$SMENOS_RUN/submit/2/forged_author.retract"
await test -e "$SMENOS_RUN/submit/2/forged_author.retract.reply"
cat "$SMENOS_RUN/submit/2/forged_author.retract.reply" > forged_author_reply
rm -f "$SMENOS_RUN/submit/2/forged_author.retract.reply"

mkdir -p "$SMENOS_RUN/submit/2/forged_cross.retract.tmp"
printf '{"submission":2}\n' > "$SMENOS_RUN/submit/2/forged_cross.retract.tmp/request.json"
mv "$SMENOS_RUN/submit/2/forged_cross.retract.tmp" "$SMENOS_RUN/submit/2/forged_cross.retract"
await test -e "$SMENOS_RUN/submit/2/forged_cross.retract.reply"
cat "$SMENOS_RUN/submit/2/forged_cross.retract.reply" > forged_cross_reply
rm -f "$SMENOS_RUN/submit/2/forged_cross.retract.reply"

mkdir -p "$SMENOS_RUN/submit/2/sym_att.replace.tmp"
printf '{"files":["answer"],"replaces":[2]}\n' > "$SMENOS_RUN/submit/2/sym_att.replace.tmp/request.json"
ln -s /etc/hostname "$SMENOS_RUN/submit/2/sym_att.replace.tmp/att.answer"
mv "$SMENOS_RUN/submit/2/sym_att.replace.tmp" "$SMENOS_RUN/submit/2/sym_att.replace"
await test -e "$SMENOS_RUN/submit/2/sym_att.replace.reply"
cat "$SMENOS_RUN/submit/2/sym_att.replace.reply" > sym_att_reply
rm -f "$SMENOS_RUN/submit/2/sym_att.replace.reply"

mkdir -p "$SMENOS_RUN/submit/2/fifo_req.retract.tmp"
mkfifo "$SMENOS_RUN/submit/2/fifo_req.retract.tmp/request.json"
mv "$SMENOS_RUN/submit/2/fifo_req.retract.tmp" "$SMENOS_RUN/submit/2/fifo_req.retract"
await test -e "$SMENOS_RUN/submit/2/fifo_req.retract.reply"
cat "$SMENOS_RUN/submit/2/fifo_req.retract.reply" > fifo_req_reply
rm -f "$SMENOS_RUN/submit/2/fifo_req.retract.reply"

printf 'untouched\n' > victim.txt
ln -s "$PWD/victim.txt" "$SMENOS_RUN/submit/2/rep_sym.retract.reply"
mkdir -p "$SMENOS_RUN/submit/2/rep_sym.retract.tmp"
printf '{"submission":2}\n' > "$SMENOS_RUN/submit/2/rep_sym.retract.tmp/request.json"
mv "$SMENOS_RUN/submit/2/rep_sym.retract.tmp" "$SMENOS_RUN/submit/2/rep_sym.retract"
is_reg_reply() { [ -f "$SMENOS_RUN/submit/2/rep_sym.retract.reply" ] && [ ! -L "$SMENOS_RUN/submit/2/rep_sym.retract.reply" ]; }
await is_reg_reply
cat "$SMENOS_RUN/submit/2/rep_sym.retract.reply" > rep_sym_reply
rm -f "$SMENOS_RUN/submit/2/rep_sym.retract.reply"

printf '8\n' > answer
submit --replaces 2 answer > sub3 2> err3
echo $? > code3

touch ready_open
await judged 1
exit 1
"#,
    ])
    .judge_json(json!({
        "command": judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(2));

    let child = folder_swarm.spawn();
    wait_for("agent 1 queued submission 2", || {
        folder_swarm.work(1, "queued").exists() && folder_swarm.work(2, ".").exists()
    });
    std::fs::write(folder_swarm.work(2, "queued"), "").expect("release agent 2");
    wait_for("agent 2 finished cross-agent probes", || {
        folder_swarm.work(2, "ready_open").exists()
    });
    std::fs::write(folder_swarm.package.join("open-s1"), "").expect("open s1");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(folder_swarm.end()["reason"], "agents_ended");

    assert_eq!(read(&folder_swarm.work(2, "r2_code")), "1\n");
    assert!(
        read(&folder_swarm.work(2, "r2_err")).contains("was not found"),
        "{}",
        read(&folder_swarm.work(2, "r2_err"))
    );
    assert!(
        read(&folder_swarm.work(2, "r2_inbox")).contains("was not found"),
        "{}",
        read(&folder_swarm.work(2, "r2_inbox"))
    );
    assert_eq!(read(&folder_swarm.work(2, "r1_code")), "1\n");
    let r1_err = read(&folder_swarm.work(2, "r1_err"));
    assert!(r1_err.contains("was not found"), "{r1_err}");
    assert!(!r1_err.contains("judging"), "{r1_err}");

    assert_eq!(read(&folder_swarm.work(2, "spoof_code")), "1\n");

    let forged_author: Value =
        serde_json::from_str(&read(&folder_swarm.work(2, "forged_author_reply")))
            .expect("forged author reply");
    assert_eq!(forged_author["status"], "error", "{forged_author}");
    assert!(
        forged_author["error"]
            .as_str()
            .expect("error text")
            .contains("unknown field"),
        "{forged_author}"
    );
    let forged_cross: Value =
        serde_json::from_str(&read(&folder_swarm.work(2, "forged_cross_reply")))
            .expect("forged cross reply");
    assert_eq!(forged_cross["status"], "error", "{forged_cross}");
    assert!(
        forged_cross["error"]
            .as_str()
            .expect("error text")
            .contains("was not found"),
        "{forged_cross}"
    );
    let sym_att: Value =
        serde_json::from_str(&read(&folder_swarm.work(2, "sym_att_reply"))).expect("sym att reply");
    assert_eq!(sym_att["status"], "error", "{sym_att}");
    assert!(
        sym_att["error"]
            .as_str()
            .expect("error text")
            .contains("not a regular file"),
        "{sym_att}"
    );
    let fifo_req: Value = serde_json::from_str(&read(&folder_swarm.work(2, "fifo_req_reply")))
        .expect("fifo req reply");
    assert_eq!(fifo_req["status"], "error", "{fifo_req}");
    assert!(
        fifo_req["error"]
            .as_str()
            .expect("error text")
            .contains("not a regular file"),
        "{fifo_req}"
    );
    let rep_sym: Value =
        serde_json::from_str(&read(&folder_swarm.work(2, "rep_sym_reply"))).expect("rep sym reply");
    assert_eq!(rep_sym["status"], "error", "{rep_sym}");
    assert_eq!(read(&folder_swarm.work(2, "victim.txt")), "untouched\n");

    assert_eq!(read(&folder_swarm.work(2, "code3")), "0\n");
    assert_eq!(read(&folder_swarm.work(2, "sub3")), "1\n");
    assert!(
        read(&folder_swarm.work(2, "err3")).contains("was not found"),
        "{}",
        read(&folder_swarm.work(2, "err3"))
    );

    assert_eq!(read(&folder_swarm.package.join("judge_log")), "1\n2\n3\n");
    assert_eq!(folder_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(folder_swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(folder_swarm.result("1", 2)["measure"], 4.0);
    assert_eq!(folder_swarm.result("2", 3)["verdict"], "valid");

    let target_swarm = Swarm::new(&[
        r#"
printf 'hold g1 10\n' > answer
submit answer > sub1 || exit 2
await test -e "$PACKAGE/started-g1"
printf '5\n' > answer
submit answer > sub2 || exit 2
touch sub2_queued
await test -e a2_done

retract 2 > r2_ok 2> r2_ok_err
echo $? > r2_ok_code

retract 2 > r2_again_out 2> r2_again_err
echo $? > r2_again_code

retract 999 > r999_out 2> r999_err
echo $? > r999_code

retract 0 2> err_zero
echo $? > code_zero
retract R-0 2> err_rzero
echo $? > code_rzero
retract -1 2> err_neg
echo $? > code_neg
retract abc 2> err_alpha
echo $? > code_alpha

printf '7\n' > answer
submit --replaces 0 answer 2> err_rep_zero
echo $? > code_rep_zero
submit --replaces R-0 answer 2> err_rep_rzero
echo $? > code_rep_rzero
submit --replaces -1 answer 2> err_rep_neg
echo $? > code_rep_neg
submit --replaces abc answer 2> err_rep_alpha
echo $? > code_rep_alpha
submit --replaces 2,2 answer 2> err_rep_dup
echo $? > code_rep_dup

submit --replaces 3 answer > sub3 2> err_self_replace
echo $? > code_self_replace

touch ready_open
res3() { ls "$session"/inbox/*-result-3.md; }
await res3

retract 1 > r1_settled_out 2> r1_settled_err
echo $? > r1_settled_code

printf 'withdraw 2 [2]\n' > answer
submit answer > sub4 || exit 2
res4() { ls "$session"/inbox/*-result-4.md; }
await res4
exit 1
"#,
        r#"
await test -e sub2_queued

retract 2 > a2_r2_out 2> a2_r2_err
echo $? > a2_r2_code

touch a2_done
exit 1
"#,
    ])
    .judge_json(json!({
        "command": judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(2));

    let lchild = target_swarm.spawn();
    wait_for("agent 1 queued sub2 in target_swarm", || {
        target_swarm.work(1, "sub2_queued").exists() && target_swarm.work(2, ".").exists()
    });
    std::fs::write(target_swarm.work(2, "sub2_queued"), "").expect("release agent 2");
    wait_for("agent 2 finished retract probe", || {
        target_swarm.work(2, "a2_done").exists()
    });
    std::fs::write(target_swarm.work(1, "a2_done"), "").expect("release agent 1");
    wait_for("agent 1 ready to open g1", || {
        target_swarm.work(1, "ready_open").exists()
    });
    std::fs::write(target_swarm.package.join("open-g1"), "").expect("open g1");
    let lout = finished(lchild);
    assert!(
        lout.status.success(),
        "{}",
        String::from_utf8_lossy(&lout.stderr)
    );
    assert_eq!(target_swarm.end()["reason"], "agents_ended");

    assert_eq!(read(&target_swarm.work(2, "a2_r2_code")), "1\n");
    assert!(
        read(&target_swarm.work(2, "a2_r2_err")).contains("was not found"),
        "{}",
        read(&target_swarm.work(2, "a2_r2_err"))
    );

    assert_eq!(read(&target_swarm.work(1, "r2_ok_code")), "0\n");
    assert_eq!(
        read(&target_swarm.work(1, "r2_ok")),
        "submission 2 retracted\n"
    );

    assert_eq!(read(&target_swarm.work(1, "r2_again_code")), "1\n");
    assert!(
        read(&target_swarm.work(1, "r2_again_err")).contains("already retracted"),
        "{}",
        read(&target_swarm.work(1, "r2_again_err"))
    );
    assert_eq!(read(&target_swarm.work(1, "r999_code")), "1\n");
    assert!(
        read(&target_swarm.work(1, "r999_err")).contains("not found"),
        "{}",
        read(&target_swarm.work(1, "r999_err"))
    );

    for (code_file, err_file) in [
        ("code_zero", "err_zero"),
        ("code_rzero", "err_rzero"),
        ("code_neg", "err_neg"),
        ("code_alpha", "err_alpha"),
        ("code_rep_zero", "err_rep_zero"),
        ("code_rep_rzero", "err_rep_rzero"),
        ("code_rep_neg", "err_rep_neg"),
        ("code_rep_alpha", "err_rep_alpha"),
        ("code_rep_dup", "err_rep_dup"),
    ] {
        assert_eq!(
            read(&target_swarm.work(1, code_file)),
            "1\n",
            "{code_file}: {}",
            read(&target_swarm.work(1, err_file))
        );
    }

    assert_eq!(read(&target_swarm.work(1, "code_self_replace")), "0\n");
    assert_eq!(read(&target_swarm.work(1, "sub3")), "3\n");
    assert!(
        read(&target_swarm.work(1, "err_self_replace"))
            .contains("a submission cannot replace itself"),
        "{}",
        read(&target_swarm.work(1, "err_self_replace"))
    );

    assert_eq!(read(&target_swarm.work(1, "r1_settled_code")), "1\n");
    assert!(
        read(&target_swarm.work(1, "r1_settled_err")).contains("already settled (valid)"),
        "{}",
        read(&target_swarm.work(1, "r1_settled_err"))
    );

    assert_eq!(read(&target_swarm.package.join("judge_log")), "1\n3\n4\n");
    assert_eq!(target_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(target_swarm.result("1", 2)["verdict"], "retracted");
    assert_eq!(target_swarm.result("1", 3)["verdict"], "valid");
    assert_eq!(target_swarm.result("1", 3)["measure"], 7.0);
    assert_eq!(target_swarm.result("1", 4)["verdict"], "invalid");
    assert_eq!(
        target_swarm.result("1", 4)["failure_reason"],
        "invalid_withdrawal"
    );

    let ldrain = target_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("drain run after retract");
    assert!(
        ldrain.status.success(),
        "{}",
        String::from_utf8_lossy(&ldrain.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&ldrain.stdout),
        "smenos: the run ended: drained\n"
    );

    std::fs::write(
        target_swarm.run.join("results/1/5.json"),
        json!({
            "number": 5,
            "agent": 1,
            "leg": 1,
            "leg_number": 5,
            "at": 1,
            "files": ["answer"],
            "verdict": "retracted",
            "failure_reason": "scientific",
            "notes": "corrupt retracted",
        })
        .to_string(),
    )
    .expect("write corrupt retracted result");
    let corrupt_err = target_swarm.refuses("status", &[]);
    assert!(
        corrupt_err.contains("failure_reason"),
        "corrupt retracted result with failure_reason must be rejected: {corrupt_err}"
    );
}

#[test]
fn under_bwrap_standard_spool_resists_retained_dirfd_mkdirat_dos_and_symlink_chmod_race() {
    let swarm = Swarm::new(&[r#"
victim=$(cat "$PACKAGE/victim_path")
python3 - "$SMENOS_RUN/submit/1" "$victim" <<'PY'
import os, sys, threading, time

spool, victim = sys.argv[1], sys.argv[2]

def start_mkdir_storm(dirfd, stop_event):
    i = 0
    while not stop_event.is_set():
        try:
            os.mkdir(f"d{i}", 0o700, dir_fd=dirfd)
        except OSError:
            pass
        i += 1

def run_dos(name, payload):
    tmp = os.path.join(spool, name + ".tmp")
    live = os.path.join(spool, name)
    reply = live + ".reply"
    os.mkdir(tmp)
    dirfd = os.open(tmp, os.O_RDONLY | os.O_DIRECTORY)
    with open(os.path.join(tmp, "request.json"), "w") as f:
        f.write(payload)
    os.mkdir(os.path.join(tmp, "seed"))
    stop = threading.Event()
    t = threading.Thread(target=start_mkdir_storm, args=(dirfd, stop), daemon=True)
    t.start()
    os.rename(tmp, live)
    deadline = time.monotonic() + 5.0
    while not os.path.exists(reply) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert os.path.exists(reply), f"no reply for {name}"
    os.remove(reply)
    return dirfd, stop, t

dos_handles = [
    run_dos("dos_retract.retract", '{"submission":99}'),
    run_dos("dos_replace.replace", '{"files":["answer"],"replaces":[99]}'),
]

raw_tmp = os.path.join(spool, "dos_raw.tmp")
raw_live = os.path.join(spool, "dos_raw")
raw_num = raw_live + ".number"
os.mkdir(raw_tmp)
raw_dirfd = os.open(raw_tmp, os.O_RDONLY | os.O_DIRECTORY)
os.mkdir(os.path.join(raw_tmp, "seed"))
raw_stop = threading.Event()
raw_thread = threading.Thread(target=start_mkdir_storm, args=(raw_dirfd, raw_stop), daemon=True)
raw_thread.start()
os.rename(raw_tmp, raw_live)
deadline = time.monotonic() + 5.0
while not os.path.exists(raw_num) and time.monotonic() < deadline:
    time.sleep(0.01)
assert os.path.exists(raw_num), "no number for dos_raw"
os.remove(raw_num)
dos_handles.append((raw_dirfd, raw_stop, raw_thread))

def swap_symlink_storm(dirfd, victim, stop_event):
    flip = 0
    while not stop_event.is_set():
        try:
            os.chmod("sub", 0o700, dir_fd=dirfd)
        except OSError:
            pass
        try:
            os.unlink("sub/x", dir_fd=dirfd)
        except OSError:
            pass
        try:
            os.rmdir("sub", dir_fd=dirfd)
        except OSError:
            try:
                os.unlink("sub", dir_fd=dirfd)
            except OSError:
                pass
        try:
            if flip % 2 == 0:
                os.symlink(victim, "sub", dir_fd=dirfd)
            else:
                os.mkdir("sub", 0o700, dir_fd=dirfd)
                fd = os.open("sub/x", os.O_WRONLY | os.O_CREAT, 0o600, dir_fd=dirfd)
                os.close(fd)
                os.chmod("sub", 0o000, dir_fd=dirfd)
        except OSError:
            pass
        flip += 1

def send_probe(tag):
    probe_tmp = os.path.join(spool, f"{tag}.retract.tmp")
    probe_live = os.path.join(spool, f"{tag}.retract")
    probe_reply = probe_live + ".reply"
    os.mkdir(probe_tmp)
    with open(os.path.join(probe_tmp, "request.json"), "w") as f:
        f.write('{"submission":99}')
    os.rename(probe_tmp, probe_live)
    deadline = time.monotonic() + 5.0
    while not os.path.exists(probe_reply) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert os.path.exists(probe_reply), f"supervisor hung on probe {tag}"
    os.remove(probe_reply)

for idx, (suffix, payload) in enumerate([
    (".retract", '{"submission":99}'),
    (".replace", '{"files":["answer"],"replaces":[99]}'),
    ("", None),
]):
    tmp = os.path.join(spool, f"symrace{idx}{suffix}.tmp")
    live = os.path.join(spool, f"symrace{idx}{suffix}")
    marker = live + (".reply" if suffix else ".number")
    os.mkdir(tmp)
    dirfd = os.open(tmp, os.O_RDONLY | os.O_DIRECTORY)
    if payload is not None:
        with open(os.path.join(tmp, "request.json"), "w") as f:
            f.write(payload)
    os.mkdir(os.path.join(tmp, "sub"), 0o700)
    with open(os.path.join(tmp, "sub", "x"), "w") as f:
        f.write("x")
    os.chmod(os.path.join(tmp, "sub"), 0o000)
    stop = threading.Event()
    t = threading.Thread(target=swap_symlink_storm, args=(dirfd, victim, stop), daemon=True)
    t.start()
    os.rename(tmp, live)
    deadline = time.monotonic() + 5.0
    while not os.path.exists(marker) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert os.path.exists(marker), f"no marker for symrace{idx}"
    os.remove(marker)
    send_probe(f"after_symrace_{idx}")
    stop.set()
    t.join(timeout=2.0)
    os.close(dirfd)

send_probe("alive_probe")

for dirfd, stop, t in dos_handles:
    stop.set()
    t.join(timeout=2.0)
    os.close(dirfd)
PY
echo 5 > answer
n=$(submit answer) || exit 2
echo "$n" > good_sub
await judged "$n"
exit 1
"#])
    .with("sandbox", json!("bwrap"))
    .with("minutes", json!(0.25));

    let victim_dir = swarm.root.join("victim_dir");
    std::fs::create_dir(&victim_dir).expect("create victim dir");
    std::fs::set_permissions(&victim_dir, std::fs::Permissions::from_mode(0o500))
        .expect("chmod victim dir 0500");
    std::fs::write(
        swarm.package.join("victim_path"),
        victim_dir.display().to_string(),
    )
    .expect("write victim path");

    swarm.ended("agents_ended");

    let victim_mode = std::fs::symlink_metadata(&victim_dir)
        .expect("stat victim dir")
        .permissions()
        .mode()
        & 0o777;
    std::fs::set_permissions(&victim_dir, std::fs::Permissions::from_mode(0o700))
        .expect("restore victim dir mode for drop");
    assert_eq!(
        victim_mode, 0o500,
        "victim_dir permissions must remain 0500, got {:o}",
        victim_mode
    );

    let good_sub: u64 = read(&swarm.work(1, "good_sub"))
        .trim()
        .parse()
        .expect("good submission number");
    assert_eq!(swarm.result("1", good_sub)["verdict"], "valid");
    assert_eq!(swarm.result("1", good_sub)["measure"], 5.0);

    let leftover: Vec<String> = std::fs::read_dir(swarm.run.join("submit-work"))
        .expect("read submit-work")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        leftover.is_empty(),
        "submit-work must be empty after run completion: {leftover:?}"
    );
}

fn assert_judge_dir_empty(swarm: &Swarm) {
    let entries: Vec<String> = std::fs::read_dir(swarm.run.join("judge"))
        .expect("read judge directory")
        .map(|entry| {
            entry
                .expect("judge entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(
        entries.is_empty(),
        "judge scratch directory must be empty after run ends: {entries:?}"
    );
}

#[test]
fn judge_recheck_validation_and_stateful_concurrency_guard() {
    for (name, recheck, expected) in [
        (
            "empty-command",
            json!({
                "command": "   \n ",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            }),
            "recheck.command",
        ),
        (
            "zero-time",
            json!({
                "command": "cat \"$SMENOS_JUDGMENT\"",
                "time_limit_seconds": 0,
                "memory_bytes": 67108864,
            }),
            "recheck",
        ),
        (
            "zero-memory",
            json!({
                "command": "cat \"$SMENOS_JUDGMENT\"",
                "time_limit_seconds": 10,
                "memory_bytes": 0,
            }),
            "recheck",
        ),
        (
            "unknown-field",
            json!({
                "command": "cat \"$SMENOS_JUDGMENT\"",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
                "sandbox": "bwrap",
            }),
            "unknown field",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).judge_json(json!({
            "command": JUDGE,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
            "recheck": recheck,
        }));
        let err = swarm.refused();
        assert!(err.contains(expected), "{name}: {err}");
    }

    let stateful_config = Swarm::new(&["exit 1"])
        .with("judge_concurrency", json!(2))
        .judge_json(json!({
            "command": r#"echo '{"valid":true,"measure":1,"notes":"ok"}'"#,
            "sandbox": "bwrap",
            "mount_results": true,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }));
    let err = stateful_config.refused();
    assert!(
        err.contains("judge_concurrency")
            && err.contains("mount_results")
            && err.contains("recheck"),
        "{err}"
    );

    let gated_bwrap_judge = r#"touch started
until [ -e "$PACKAGE/open-1" ]; do sleep 0.02; done
echo '{"valid":true,"measure":1,"notes":"ok"}'"#;
    let mut live_stateful = Swarm::new(&[r#"
echo 1 > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .with("judge_concurrency", json!(1))
    .judge_json(json!({
        "command": gated_bwrap_judge,
        "sandbox": "bwrap",
        "mount_results": true,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    let child = live_stateful.spawn();
    wait_for("bwrap stateful judge started", || {
        live_stateful.run.join("judge/1/work/started").exists()
    });
    let extend_bad = live_stateful
        .command("extend")
        .args(["--judge-concurrency", "2"])
        .output()
        .expect("run extend with concurrency 2");
    assert_eq!(extend_bad.status.code(), Some(1));
    let extend_err = String::from_utf8_lossy(&extend_bad.stderr);
    assert!(
        extend_err.contains("judge_concurrency")
            && extend_err.contains("mount_results")
            && extend_err.contains("recheck"),
        "{extend_err}"
    );
    let extend_ok = live_stateful
        .command("extend")
        .args(["--judge-concurrency", "1"])
        .output()
        .expect("run extend with concurrency 1");
    assert!(
        extend_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&extend_ok.stderr)
    );
    std::fs::write(live_stateful.package.join("open-1"), "").expect("open gate");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(live_stateful.end()["reason"], "agents_ended");

    live_stateful.config["judge_concurrency"] = json!(2);
    let continue_err = live_stateful.refuses("continue", &[]);
    assert!(
        continue_err.contains("judge_concurrency") && continue_err.contains("recheck"),
        "{continue_err}"
    );
    let drain_err = live_stateful.refuses("drain", &[]);
    assert!(
        drain_err.contains("judge_concurrency") && drain_err.contains("recheck"),
        "{drain_err}"
    );

    let stateless = Swarm::new(&[r#"
echo 1 > answer; submit answer > /dev/null
echo 2 > answer; submit answer > /dev/null
await judged 2
exit 1"#])
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(2))
    .judge_json(json!({
        "command": gated_bwrap_judge,
        "sandbox": "bwrap",
        "mount_results": false,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    let child = stateless.spawn();
    wait_for("stateless bwrap judge started", || {
        stateless.run.join("judge/1/work/started").exists()
    });
    let extend_stateless = stateless
        .command("extend")
        .args(["--judge-concurrency", "3"])
        .output()
        .expect("extend stateless concurrency");
    assert!(
        extend_stateless.status.success(),
        "{}",
        String::from_utf8_lossy(&extend_stateless.stderr)
    );
    std::fs::write(stateless.package.join("open-1"), "").expect("open stateless gate");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stateless.end()["reason"], "agents_ended");
    assert_judge_dir_empty(&stateless);
}

#[test]
fn judge_recheck_parallel_execution_clean_skip_and_arrival_ordered_commit_with_delta() {
    let judge_cmd = r#"set -f; set -- $(cat answer)
gate=$1
measure=$2
withdraws=$3
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
touch "$PACKAGE/done-$gate"
echo "{\"valid\":true,\"measure\":$measure,\"notes\":\"prelim-$gate\",\"withdraws\":$withdraws}""#;

    let recheck_cmd = r#"python3 - <<'PY'
import json, os, shutil
sub = os.environ["SMENOS_SUBMISSION"]
pkg = os.environ["PACKAGE"]
with open(os.path.join(pkg, "recheck_log"), "a") as f:
    f.write(f"{sub}\n")
shutil.copyfile(os.environ["SMENOS_JUDGMENT"], os.path.join(pkg, f"judgment-{sub}.json"))
shutil.copyfile(os.environ["SMENOS_COMMIT_DELTA"], os.path.join(pkg, f"delta-{sub}.json"))
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
j["notes"] = j["notes"] + ":rechecked"
print(json.dumps(j))
PY"#;

    let swarm = Swarm::new(&[r#"
echo 'g1 10 [0]' > answer; submit answer > /dev/null
echo 'g2 20 []' > answer; submit answer > /dev/null
echo 'g3 30 []' > answer; submit answer > /dev/null
echo 'g4 40 []' > answer; submit answer > /dev/null
await judged 4
exit 1"#])
    .starting_record("g0 100 []\n")
    .with("judge_concurrency", json!(3))
    .with("max_pending_per_agent", json!(4))
    .judge_json(json!({
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": recheck_cmd,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));

    std::fs::write(swarm.package.join("open-g0"), "").expect("open g0");
    let child = swarm.spawn();
    wait_for("first three judges running in parallel", || {
        swarm.package.join("started-g1").exists()
            && swarm.package.join("started-g2").exists()
            && swarm.package.join("started-g3").exists()
    });
    assert!(
        !swarm.package.join("started-g4").exists(),
        "sub 4 should wait for one of the 3 slots"
    );

    std::fs::write(swarm.package.join("open-g2"), "").expect("open g2");
    std::fs::write(swarm.package.join("open-g3"), "").expect("open g3");
    wait_for("sub 2 and sub 3 finished and sub 4 took freed slot", || {
        swarm.package.join("done-g2").exists()
            && swarm.package.join("done-g3").exists()
            && swarm.package.join("started-g4").exists()
    });
    assert!(
        !swarm.run.join("results/1/2.json").exists()
            && !swarm.run.join("results/1/3.json").exists(),
        "completed later submissions must buffer in ready until sub 1 commits"
    );

    std::fs::write(swarm.package.join("open-g4"), "").expect("open g4");
    wait_for("sub 4 done before sub 1 opens", || {
        swarm.package.join("done-g4").exists()
    });
    assert!(!swarm.run.join("results/1/4.json").exists());

    std::fs::write(swarm.package.join("open-g1"), "").expect("open g1");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert_judge_dir_empty(&swarm);

    let result_order: Vec<u64> = swarm
        .events_named("result")
        .iter()
        .map(|event| event["number"].as_u64().expect("result number"))
        .collect();
    assert_eq!(result_order, vec![0, 1, 2, 3, 4]);

    let recheck_events: Vec<(u64, u64, u64)> = swarm
        .events_named("recheck")
        .iter()
        .map(|event| {
            (
                event["number"].as_u64().expect("number"),
                event["snapshot_version"]
                    .as_u64()
                    .expect("snapshot_version"),
                event["current_version"].as_u64().expect("current_version"),
            )
        })
        .collect();
    assert_eq!(recheck_events, vec![(2, 1, 2), (3, 1, 3), (4, 1, 4)]);
    assert_eq!(read(&swarm.package.join("recheck_log")), "2\n3\n4\n");

    assert_eq!(swarm.result("package", 0)["verdict"], "withdrawn");
    assert_eq!(swarm.result("package", 0)["withdrawn_by"], 1);
    assert_eq!(swarm.result("1", 1)["notes"], "prelim-g1");
    assert_eq!(swarm.result("1", 2)["notes"], "prelim-g2:rechecked");
    assert_eq!(swarm.result("1", 3)["notes"], "prelim-g3:rechecked");
    assert_eq!(swarm.result("1", 4)["notes"], "prelim-g4:rechecked");

    let j2: Value =
        serde_json::from_str(&read(&swarm.package.join("judgment-2.json"))).expect("judgment 2");
    assert_eq!(
        j2,
        json!({"valid": true, "measure": 20.0, "notes": "prelim-g2", "withdraws": []})
    );
    let d2: Value =
        serde_json::from_str(&read(&swarm.package.join("delta-2.json"))).expect("delta 2");
    assert_eq!(d2["snapshot_version"], 1);
    assert_eq!(d2["current_version"], 2);
    let d2_committed: Vec<u64> = d2["committed"]
        .as_array()
        .expect("committed array")
        .iter()
        .map(|entry| entry["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(d2_committed, vec![1]);
    assert_eq!(d2["withdrawn"], json!([{"number": 0, "withdrawn_by": 1}]));

    let d4: Value =
        serde_json::from_str(&read(&swarm.package.join("delta-4.json"))).expect("delta 4");
    assert_eq!(d4["snapshot_version"], 1);
    assert_eq!(d4["current_version"], 4);
    let d4_committed: Vec<u64> = d4["committed"]
        .as_array()
        .expect("committed array")
        .iter()
        .map(|entry| entry["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(d4_committed, vec![1, 2, 3]);
    assert_eq!(d4["withdrawn"], json!([{"number": 0, "withdrawn_by": 1}]));

    let serial_swarm = Swarm::new(&[r#"
echo 's1 10 []' > answer; submit answer > /dev/null
echo 's2 20 []' > answer; submit answer > /dev/null
await judged 2
exit 1"#])
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(2))
    .judge_json(json!({
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": recheck_cmd,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(serial_swarm.package.join("open-s1"), "").expect("open s1");
    std::fs::write(serial_swarm.package.join("open-s2"), "").expect("open s2");
    serial_swarm.ended("agents_ended");
    assert!(serial_swarm.events_named("recheck").is_empty());
    assert!(!serial_swarm.package.join("recheck_log").exists());
    assert_judge_dir_empty(&serial_swarm);
}

#[test]
fn judge_recheck_resolves_all_four_e1_conflict_classes() {
    let swarm_a = Swarm::new(&[r#"
printf 'hold g1 {"valid":true,"dedup_key":"vuln/reentrancy","notes":"sub1"}\n' > answer
submit answer > /dev/null
printf 'hold g2 {"valid":true,"dedup_key":"vuln/reentrancy","notes":"sub2"}\n' > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(2))
    .judge_json(json!({
        "command": FRONTIER_JUDGE,
        "objective": { "kind": "catalog" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": "cat \"$SMENOS_JUDGMENT\"",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    let child_a = swarm_a.spawn();
    wait_for("class A both started", || {
        swarm_a.package.join("started-g1").exists() && swarm_a.package.join("started-g2").exists()
    });
    std::fs::write(swarm_a.package.join("open-g2"), "").expect("open g2 first");
    wait_for("class A sub 2 still buffered before sub 1 opens", || {
        !swarm_a.run.join("judge/2/work").exists()
    });
    std::fs::write(swarm_a.package.join("open-g1"), "").expect("open g1");
    let out_a = finished(child_a);
    assert!(
        out_a.status.success(),
        "{}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert_eq!(swarm_a.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_a.result("1", 1)["dedup_key"], "vuln/reentrancy");
    assert_eq!(swarm_a.result("1", 2)["verdict"], "invalid");
    assert_eq!(swarm_a.result("1", 2)["failure_reason"], "duplicate_key");
    assert!(
        swarm_a.result("1", 2)["notes"]
            .as_str()
            .expect("notes")
            .contains("R-1")
    );
    assert_judge_dir_empty(&swarm_a);

    let recheck_b = r#"python3 - <<'PY'
import json, os
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
with open(os.environ["SMENOS_COMMIT_DELTA"]) as f:
    delta = json.load(f)
my_cause = j.get("tags", {}).get("root_cause")
for committed in delta["committed"]:
    if committed.get("verdict") == "valid":
        other_cause = committed.get("tags", {}).get("root_cause")
        if my_cause and other_cause == my_cause:
            print(json.dumps({
                "valid": False,
                "notes": f"semantic duplicate of R-{committed['number']} ({my_cause})",
            }))
            raise SystemExit(0)
print(json.dumps(j))
PY"#;
    let swarm_b = Swarm::new(&[r#"
printf 'hold g1 {"valid":true,"dedup_key":"vault/bug-a","tags":{"root_cause":"rounding"},"notes":"sub1"}\n' > answer
submit answer > /dev/null
printf 'hold g2 {"valid":true,"dedup_key":"vault/bug-b","tags":{"root_cause":"rounding"},"notes":"sub2"}\n' > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(2))
    .judge_json(json!({
        "command": FRONTIER_JUDGE,
        "objective": { "kind": "catalog" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": recheck_b,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    let child_b = swarm_b.spawn();
    wait_for("class B both started", || {
        swarm_b.package.join("started-g1").exists() && swarm_b.package.join("started-g2").exists()
    });
    std::fs::write(swarm_b.package.join("open-g2"), "").expect("open g2 first");
    wait_for("class B sub 2 moved to ready", || {
        !swarm_b.run.join("judge/2/work").exists()
    });
    std::fs::write(swarm_b.package.join("open-g1"), "").expect("open g1");
    let out_b = finished(child_b);
    assert!(
        out_b.status.success(),
        "{}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    assert_eq!(swarm_b.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_b.result("1", 2)["verdict"], "invalid");
    assert_eq!(swarm_b.result("1", 2)["failure_reason"], "scientific");
    assert!(
        swarm_b.result("1", 2)["notes"]
            .as_str()
            .expect("notes")
            .contains("semantic duplicate of R-1")
    );
    assert_judge_dir_empty(&swarm_b);

    let judge_c = r#"set -f; set -- $(cat answer)
gate=$1
kind=$2
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
echo "mutated-by-judge" > answer
case "$kind" in
  base) echo '{"valid":true,"measure":100,"notes":"starting base"}' ;;
  withdraw0) echo '{"valid":true,"measure":10,"notes":"withdraws 0","withdraws":[0]}' ;;
  cites0) echo '{"valid":true,"measure":5,"notes":"built on R-0"}' ;;
esac"#;
    let recheck_c = r#"python3 - <<'PY'
import json, os
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
with open(os.environ["SMENOS_COMMIT_DELTA"]) as f:
    delta = json.load(f)
withdrawn = {entry["number"]: entry["withdrawn_by"] for entry in delta["withdrawn"]}
content = open("answer").read().strip()
assert content != "mutated-by-judge", "recheck must receive original unmutated files"
parts = content.split()
kind = parts[1]
if kind == "cites0" and 0 in withdrawn:
    print(json.dumps({
        "valid": False,
        "notes": f"stale base R-0 withdrawn by R-{withdrawn[0]}",
    }))
    raise SystemExit(0)
j["withdraws"] = [n for n in j.get("withdraws", []) if n not in withdrawn]
print(json.dumps(j))
PY"#;
    let swarm_c = Swarm::new(&[r#"
echo 'g1 withdraw0' > answer; submit answer > /dev/null
echo 'g2 withdraw0' > answer; submit answer > /dev/null
echo 'g3 cites0' > answer; submit answer > /dev/null
await judged 3
exit 1"#])
    .starting_record("g0 base\n")
    .with("judge_concurrency", json!(3))
    .with("max_pending_per_agent", json!(3))
    .judge_json(json!({
        "command": judge_c,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": recheck_c,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(swarm_c.package.join("open-g0"), "").expect("open g0");
    let child_c = swarm_c.spawn();
    wait_for("class C all 3 started", || {
        swarm_c.package.join("started-g1").exists()
            && swarm_c.package.join("started-g2").exists()
            && swarm_c.package.join("started-g3").exists()
    });
    std::fs::write(swarm_c.package.join("open-g2"), "").expect("open g2");
    std::fs::write(swarm_c.package.join("open-g3"), "").expect("open g3");
    wait_for("class C sub 2 and 3 in ready", || {
        !swarm_c.run.join("judge/2/work").exists() && !swarm_c.run.join("judge/3/work").exists()
    });
    std::fs::write(swarm_c.package.join("open-g1"), "").expect("open g1");
    let out_c = finished(child_c);
    assert!(
        out_c.status.success(),
        "{}",
        String::from_utf8_lossy(&out_c.stderr)
    );
    assert_eq!(swarm_c.result("package", 0)["verdict"], "withdrawn");
    assert_eq!(swarm_c.result("package", 0)["withdrawn_by"], 1);
    assert_eq!(swarm_c.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_c.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm_c.result("1", 3)["verdict"], "invalid");
    assert_eq!(swarm_c.result("1", 3)["failure_reason"], "scientific");
    assert!(
        swarm_c.result("1", 3)["notes"]
            .as_str()
            .expect("notes")
            .contains("stale base R-0 withdrawn by R-1")
    );
    assert_judge_dir_empty(&swarm_c);

    let recheck_d = r#"python3 - <<'PY'
import json, os
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
with open(os.environ["SMENOS_COMMIT_DELTA"]) as f:
    delta = json.load(f)
mine = j["metrics"]
for committed in delta["committed"]:
    if committed.get("verdict") != "valid":
        continue
    other = committed["metrics"]
    if other["gap"] <= mine["gap"] and other["work"] <= mine["work"]:
        print(json.dumps({
            "valid": False,
            "notes": f"does not strictly advance prior R-{committed['number']}",
        }))
        raise SystemExit(0)
print(json.dumps(j))
PY"#;
    let swarm_d = Swarm::new(&[r#"
printf 'hold g1 {"valid":true,"metrics":{"gap":2,"work":5},"notes":"strong"}\n' > answer
submit answer > /dev/null
printf 'hold g2 {"valid":true,"metrics":{"gap":4,"work":10},"notes":"weaker"}\n' > answer
submit answer > /dev/null
printf 'hold g3 {"valid":true,"metrics":{"gap":2,"work":5},"notes":"tie"}\n' > answer
submit answer > /dev/null
await judged 3
exit 1"#])
    .with("judge_concurrency", json!(3))
    .with("max_pending_per_agent", json!(3))
    .judge_json(json!({
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "pareto-frontier",
            "metrics": {"gap": "lower", "work": "lower"},
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": recheck_d,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    let child_d = swarm_d.spawn();
    wait_for("class D all 3 started", || {
        swarm_d.package.join("started-g1").exists()
            && swarm_d.package.join("started-g2").exists()
            && swarm_d.package.join("started-g3").exists()
    });
    std::fs::write(swarm_d.package.join("open-g2"), "").expect("open g2");
    std::fs::write(swarm_d.package.join("open-g3"), "").expect("open g3");
    wait_for("class D sub 2 and 3 in ready", || {
        !swarm_d.run.join("judge/2/work").exists() && !swarm_d.run.join("judge/3/work").exists()
    });
    std::fs::write(swarm_d.package.join("open-g1"), "").expect("open g1");
    let out_d = finished(child_d);
    assert!(
        out_d.status.success(),
        "{}",
        String::from_utf8_lossy(&out_d.stderr)
    );
    assert_eq!(swarm_d.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_d.result("1", 2)["verdict"], "invalid");
    assert_eq!(swarm_d.result("1", 2)["failure_reason"], "scientific");
    assert_eq!(swarm_d.result("1", 3)["verdict"], "invalid");
    assert_eq!(swarm_d.result("1", 3)["failure_reason"], "scientific");
    assert_judge_dir_empty(&swarm_d);
}

#[test]
fn judge_recheck_bwrap_sandbox_and_isolation() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock judge proxy upstream");
    let port = listener.local_addr().expect("mock addr").port();
    let seen_auth = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let seen_auth_bg = Arc::clone(&seen_auth);
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let seen_auth_bg = Arc::clone(&seen_auth_bg);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    return;
                }
                let mut content_length = 0usize;
                let mut auth_hdr = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("authorization") {
                            auth_hdr = Some(v.trim().to_owned());
                        }
                    }
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                seen_auth_bg.lock().expect("lock auth").push(auth_hdr);
                let payload = r#"{"ok":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });

    let judge_cmd = r#"orig=$(cat answer)
touch started
if [ "$SMENOS_SUBMISSION" = "1" ]; then
  until [ -e "$PACKAGE/open-1" ]; do sleep 0.02; done
fi
echo "mutated-in-judge" > answer
echo "{\"valid\":true,\"measure\":$orig,\"notes\":\"prelim-$SMENOS_SUBMISSION\"}""#;

    let recheck_cmd = r#"python3 - <<'PY'
import json, os, socket

orig = open("answer").read().strip()
assert orig == "20", f"expected unmutated submission file 20, got {orig!r}"
assert "SMENOS_RUN" not in os.environ, "SMENOS_RUN must be unset in bwrap"

j_path = os.environ["SMENOS_JUDGMENT"]
d_path = os.environ["SMENOS_COMMIT_DELTA"]
results_dir = os.environ["SMENOS_RESULTS"]
proxy_sock = os.environ["SMENOS_PROXY_SOCKET"]

assert j_path == "/run/smenos-recheck/judgment.json", j_path
assert d_path == "/run/smenos-recheck/delta.json", d_path
assert results_dir == "/results", results_dir
assert proxy_sock == "/run/smenos-proxy/default.sock", proxy_sock
assert os.environ["SMENOS_PROXY_SOCKET_DEFAULT"] == "/run/smenos-proxy/default.sock"
assert json.loads(os.environ["SMENOS_PROXY_SOCKETS"]) == {"default": "/run/smenos-proxy/default.sock"}

for ro_path in [j_path, d_path, os.path.join(results_dir, "1", "1.json")]:
    try:
        with open(ro_path, "a") as f:
            f.write("x")
        raise AssertionError(f"expected read-only mount for {ro_path}")
    except OSError:
        pass

with open(j_path) as f:
    j = json.load(f)
with open(d_path) as f:
    d = json.load(f)
assert j["measure"] == 20.0
assert [c["number"] for c in d["committed"]] == [1]

with open(os.path.join(results_dir, "1", "1.json")) as f:
    r1 = json.load(f)
assert r1["measure"] == 10.0

secret_paths = open("/package/secret_paths").read().splitlines()
for secret in secret_paths:
    assert not os.path.exists(secret), f"secret path visible inside bwrap recheck: {secret}"

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.connect(proxy_sock)
body = b'{"model":"test","messages":[]}'
req = (
    b"POST /chat/completions HTTP/1.1\r\n"
    b"Host: localhost\r\n"
    b"Content-Type: application/json\r\n"
    + f"Content-Length: {len(body)}\r\n\r\n".encode()
    + body
)
sock.sendall(req)
resp = b""
while True:
    chunk = sock.recv(4096)
    if not chunk:
        break
    resp += chunk
sock.close()
assert b'{"ok":true}' in resp, resp

j["notes"] = "bwrap-recheck-verified"
print(json.dumps(j))
PY"#;

    let swarm = Swarm::new(&[r#"
echo 10 > answer; submit answer > /dev/null
echo 20 > answer; submit answer > /dev/null
await judged 2
exit 1"#]);
    let judge_auth_dir = swarm.root.join("judge-auth");
    std::fs::create_dir_all(&judge_auth_dir).expect("create judge auth dir");
    let judge_auth = judge_auth_dir.join("openrouter.json");
    std::fs::write(&judge_auth, r#"{"api_key":"sk-recheck-secret"}"#).expect("write judge auth");
    std::fs::write(
        swarm.package.join("secret_paths"),
        format!(
            "{}\n{}\n{}\n",
            swarm.run.join("config.json").display(),
            swarm.run.join("journal.jsonl").display(),
            judge_auth.display()
        ),
    )
    .expect("write secret paths");

    let swarm = swarm
        .with("judge_concurrency", json!(2))
        .with("max_pending_per_agent", json!(2))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": format!("http://127.0.0.1:{port}/v1"),
                    "auth_file": judge_auth,
                },
            }),
        )
        .judge_json(json!({
            "command": judge_cmd,
            "sandbox": "bwrap",
            "mount_results": true,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
            "recheck": {
                "command": recheck_cmd,
                "time_limit_seconds": 30,
                "memory_bytes": 134217728,
            },
        }));

    let child = swarm.spawn();
    wait_for("sub 1 started and sub 2 buffered in ready", || {
        swarm.run.join("judge/1/work/started").exists()
            && swarm.run.join("judge/2").is_dir()
            && !swarm.run.join("judge/2/work").exists()
    });
    std::fs::write(swarm.package.join("open-1"), "").expect("open sub 1");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["notes"], "bwrap-recheck-verified");
    assert_eq!(
        seen_auth.lock().expect("lock seen auth").as_slice(),
        &[Some("Bearer sk-recheck-secret".to_owned())]
    );
    assert_judge_dir_empty(&swarm);
}

#[test]
fn judge_recheck_lifecycle_retract_non_scientific_skip_and_usage_limit_resume() {
    let retract_judge = r#"set -f; set -- $(cat answer)
gate=$1
measure=$2
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":$measure,\"notes\":\"ok\"}""#;
    let retract_recheck = r#"touch "$PACKAGE/recheck-started-$SMENOS_SUBMISSION"
until [ -e "$PACKAGE/open-recheck-$SMENOS_SUBMISSION" ]; do sleep 0.02; done
cat "$SMENOS_JUDGMENT""#;

    let retract_swarm = Swarm::new(&[
        r#"
echo 'g1 10' > answer; submit answer > /dev/null
echo 'g2 20' > answer; submit answer > /dev/null
await test -e "$PACKAGE/test-retract-ready"
retract 2 > a1_ready_out 2> a1_ready_err
echo $? > a1_ready_code
touch "$PACKAGE/a1-done-ready"
await test -e "$PACKAGE/test-retract-rechecking"
retract 2 > a1_recheck_out 2> a1_recheck_err
echo $? > a1_recheck_code
touch "$PACKAGE/a1-done-rechecking"
await judged 2
exit 1"#,
        r#"
await test -e "$PACKAGE/test-retract-ready"
retract 2 > a2_ready_out 2> a2_ready_err
echo $? > a2_ready_code
touch "$PACKAGE/a2-done-ready"
await test -e "$PACKAGE/test-retract-rechecking"
retract 2 > a2_recheck_out 2> a2_recheck_err
echo $? > a2_recheck_code
touch "$PACKAGE/a2-done-rechecking"
exit 1"#,
    ])
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(2))
    .judge_json(json!({
        "command": retract_judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": retract_recheck,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));

    let rchild = retract_swarm.spawn();
    wait_for("retract test sub 1 and sub 2 started", || {
        retract_swarm.package.join("started-g1").exists()
            && retract_swarm.package.join("started-g2").exists()
    });
    std::fs::write(retract_swarm.package.join("open-g2"), "").expect("open g2");
    wait_for("sub 2 sitting in ready", || {
        !retract_swarm.run.join("judge/2/work").exists()
            && retract_swarm.run.join("judge/2").exists()
    });
    std::fs::write(retract_swarm.package.join("test-retract-ready"), "").expect("trigger ready");
    wait_for("both agents tested retract on ready", || {
        retract_swarm.package.join("a1-done-ready").exists()
            && retract_swarm.package.join("a2-done-ready").exists()
    });
    std::fs::write(retract_swarm.package.join("open-g1"), "").expect("open g1");
    wait_for("sub 2 entered rechecking", || {
        retract_swarm.package.join("recheck-started-2").exists()
    });
    std::fs::write(retract_swarm.package.join("test-retract-rechecking"), "")
        .expect("trigger rechecking");
    wait_for("both agents tested retract on rechecking", || {
        retract_swarm.package.join("a1-done-rechecking").exists()
            && retract_swarm.package.join("a2-done-rechecking").exists()
    });
    std::fs::write(retract_swarm.package.join("open-recheck-2"), "").expect("open recheck 2");
    let rout = finished(rchild);
    assert!(
        rout.status.success(),
        "{}",
        String::from_utf8_lossy(&rout.stderr)
    );
    assert_eq!(read(&retract_swarm.work(1, "a1_ready_code")), "1\n");
    assert!(read(&retract_swarm.work(1, "a1_ready_err")).contains("it is already judging"));
    assert_eq!(read(&retract_swarm.work(2, "a2_ready_code")), "1\n");
    assert!(read(&retract_swarm.work(2, "a2_ready_err")).contains("was not found"));
    assert_eq!(read(&retract_swarm.work(1, "a1_recheck_code")), "1\n");
    assert!(read(&retract_swarm.work(1, "a1_recheck_err")).contains("it is already judging"));
    assert_eq!(read(&retract_swarm.work(2, "a2_recheck_code")), "1\n");
    assert!(read(&retract_swarm.work(2, "a2_recheck_err")).contains("was not found"));
    assert_eq!(retract_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(retract_swarm.result("1", 2)["verdict"], "valid");
    assert_judge_dir_empty(&retract_swarm);

    let skip_judge = r#"val=$(cat answer)
case "$val" in
  hold1)
    touch "$PACKAGE/started-1"
    until [ -e "$PACKAGE/open-1" ]; do sleep 0.02; done
    echo '{"valid":true,"measure":10,"notes":"sub1","withdraws":[0]}'
    ;;
  bad-sub)
    echo '{"valid":false,"failure_reason":"invalid_submission","notes":"bad format"}'
    ;;
  refusal)
    echo '{"valid":false,"failure_reason":"judge_refusal","notes":"refused"}'
    ;;
  sci-refute)
    echo '{"valid":false,"notes":"refutes R-0","withdraws":[0]}'
    ;;
  good)
    echo '{"valid":true,"measure":20,"notes":"sub5"}'
    ;;
esac"#;
    let skip_recheck = r#"python3 - <<'PY'
import json, os
sub = os.environ["SMENOS_SUBMISSION"]
pkg = os.environ["PACKAGE"]
with open(os.path.join(pkg, "rechecked"), "a") as f:
    f.write(f"{sub}\n")
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
with open(os.environ["SMENOS_COMMIT_DELTA"]) as f:
    d = json.load(f)
if not j["valid"]:
    assert j["failure_reason"] == "scientific", j
    withdrawn = {entry["number"] for entry in d["withdrawn"]}
    j["withdraws"] = [n for n in j.get("withdraws", []) if n not in withdrawn]
    j["notes"] = j["notes"] + ":rechecked"
print(json.dumps(j))
PY"#;
    let skip_swarm = Swarm::new(&[r#"
echo hold1 > answer; submit answer > /dev/null
echo bad-sub > answer; submit answer > /dev/null
echo refusal > answer; submit answer > /dev/null
echo sci-refute > answer; submit answer > /dev/null
echo good > answer; submit answer > /dev/null
await judged 5
exit 1"#])
    .starting_record("good\n")
    .with("judge_concurrency", json!(5))
    .with("max_pending_per_agent", json!(5))
    .judge_json(json!({
        "command": skip_judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": skip_recheck,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    let schild = skip_swarm.spawn();
    wait_for("sub 1 started and non-scientific subs finished", || {
        skip_swarm.package.join("started-1").exists()
            && !skip_swarm.run.join("judge/2").exists()
            && !skip_swarm.run.join("judge/3").exists()
            && skip_swarm.run.join("judge/4").exists()
            && !skip_swarm.run.join("judge/4/work").exists()
            && skip_swarm.run.join("judge/5").exists()
            && !skip_swarm.run.join("judge/5/work").exists()
    });
    assert!(
        !skip_swarm.run.join("results/1/2.json").exists()
            && !skip_swarm.run.join("results/1/3.json").exists(),
        "non-scientific failures must still wait for arrival order"
    );
    std::fs::write(skip_swarm.package.join("open-1"), "").expect("open sub 1");
    let sout = finished(schild);
    assert!(
        sout.status.success(),
        "{}",
        String::from_utf8_lossy(&sout.stderr)
    );
    let order: Vec<u64> = skip_swarm
        .events_named("result")
        .iter()
        .map(|e| e["number"].as_u64().expect("num"))
        .collect();
    assert_eq!(order, vec![0, 1, 2, 3, 4, 5]);
    assert_eq!(skip_swarm.result("package", 0)["verdict"], "withdrawn");
    assert_eq!(skip_swarm.result("package", 0)["withdrawn_by"], 1);
    assert_eq!(
        skip_swarm.result("1", 2)["failure_reason"],
        "invalid_submission"
    );
    assert_eq!(skip_swarm.result("1", 3)["failure_reason"], "judge_refusal");
    assert_eq!(skip_swarm.result("1", 4)["failure_reason"], "scientific");
    assert_eq!(skip_swarm.result("1", 4)["notes"], "refutes R-0:rechecked");
    assert_eq!(skip_swarm.result("1", 5)["verdict"], "valid");
    assert_eq!(read(&skip_swarm.package.join("rechecked")), "4\n5\n");
    assert_judge_dir_empty(&skip_swarm);

    let limit_judge = r#"set -f; set -- $(cat answer)
gate=$1
measure=$2
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":$measure,\"notes\":\"ok\"}""#;
    let limit_recheck = r#"if [ -e "$PACKAGE/recheck-limit" ]; then
  echo "recheck quota exhausted" >&2
  exit 3
fi
echo "$SMENOS_SUBMISSION" >> "$PACKAGE/recheck-ok"
cat "$SMENOS_JUDGMENT""#;
    let limit_swarm = Swarm::new(&[r#"
echo 'g1 10' > answer; submit answer > /dev/null || exit 2
echo 'g2 20' > answer; submit answer > /dev/null || exit 2
echo 'g3 30' > answer; submit answer > /dev/null || exit 2
idle"#])
    .with("judge_concurrency", json!(3))
    .with("max_pending_per_agent", json!(3))
    .judge_json(json!({
        "command": limit_judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": limit_recheck,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(limit_swarm.package.join("recheck-limit"), "").expect("arm recheck limit");
    let lchild = limit_swarm.spawn();
    wait_for("limit swarm all 3 judging", || {
        limit_swarm.package.join("started-g1").exists()
            && limit_swarm.package.join("started-g2").exists()
            && limit_swarm.package.join("started-g3").exists()
    });
    std::fs::write(limit_swarm.package.join("open-g2"), "").expect("open g2");
    std::fs::write(limit_swarm.package.join("open-g3"), "").expect("open g3");
    wait_for("sub 2 and sub 3 moved to ready", || {
        !limit_swarm.run.join("judge/2/work").exists()
            && !limit_swarm.run.join("judge/3/work").exists()
    });
    std::fs::write(limit_swarm.package.join("open-g1"), "").expect("open g1");
    let lout = finished(lchild);
    assert!(
        lout.status.success(),
        "{}",
        String::from_utf8_lossy(&lout.stderr)
    );
    let end = limit_swarm.end();
    assert_eq!(end["reason"], "judge_usage_limit");
    assert_eq!(end["submission"], 2);
    assert_eq!(end["output_last_line"], "recheck quota exhausted");
    assert_eq!(limit_swarm.result("1", 1)["verdict"], "valid");
    assert!(!limit_swarm.run.join("results/1/2.json").exists());
    assert!(!limit_swarm.run.join("results/1/3.json").exists());
    assert_judge_dir_empty(&limit_swarm);

    std::fs::remove_file(limit_swarm.package.join("recheck-limit")).expect("clear recheck limit");
    std::fs::remove_file(limit_swarm.run.join("results/1/3/answer"))
        .expect("make sub 3 unreadable to test unreadable files arrival ordering");
    std::fs::remove_file(limit_swarm.package.join("open-g2")).expect("close g2 for drain");
    std::fs::remove_file(limit_swarm.package.join("started-g2")).expect("clear started-g2");

    let drain_child = limit_swarm
        .command("drain")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn drain");
    wait_for("drain started sub 2", || {
        limit_swarm.package.join("started-g2").exists()
    });
    assert!(
        !limit_swarm.run.join("results/1/3.json").exists(),
        "unreadable sub 3 must wait behind in-flight sub 2 in arrival order"
    );
    std::fs::write(limit_swarm.package.join("open-g2"), "").expect("open g2 in drain");
    let drain_out = finished(drain_child);
    assert!(
        drain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain_out.stdout),
        "smenos: the run ended: drained\n"
    );
    let drained_order: Vec<u64> = limit_swarm
        .events_named("result")
        .iter()
        .map(|e| e["number"].as_u64().expect("num"))
        .collect();
    assert_eq!(drained_order, vec![1, 2, 3]);
    assert_eq!(limit_swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(limit_swarm.result("1", 3)["verdict"], "invalid");
    assert_eq!(
        limit_swarm.result("1", 3)["failure_reason"],
        "invalid_submission"
    );
    assert!(
        !limit_swarm.package.join("recheck-ok").exists(),
        "sub 2 clean snapshot and sub 3 invalid_submission must both skip recheck"
    );
    assert_judge_dir_empty(&limit_swarm);
}

#[test]
fn judge_recheck_errors_timeouts_bounded_drain_continue_and_lowest_limit_tie() {
    let err_judge = r#"set -f; set -- $(cat answer)
gate=$1
mode=$2
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":10,\"notes\":\"$mode\"}""#;
    let err_recheck = r#"python3 - <<'PY'
import json, os, sys, time
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
mode = j["notes"]
if mode == "timeout":
    time.sleep(10)
elif mode == "crash":
    print("recheck exploded", file=sys.stderr)
    sys.exit(9)
elif mode == "badjson":
    print("not-json-at-all")
    sys.exit(0)
elif mode == "refusal":
    print(json.dumps({"valid": False, "failure_reason": "judge_refusal", "notes": "recheck refused"}))
    sys.exit(0)
print(json.dumps(j))
PY"#;

    let err_swarm = Swarm::new(&[r#"
echo 'g1 ok' > answer; submit answer > /dev/null
echo 'g2 timeout' > answer; submit answer > /dev/null
echo 'g3 crash' > answer; submit answer > /dev/null
echo 'g4 badjson' > answer; submit answer > /dev/null
echo 'g5 refusal' > answer; submit answer > /dev/null
await judged 5
exit 1"#])
    .with("judge_concurrency", json!(5))
    .with("max_pending_per_agent", json!(5))
    .judge_json(json!({
        "command": err_judge,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": err_recheck,
            "time_limit_seconds": 1,
            "memory_bytes": 67108864,
        },
    }));
    let echild = err_swarm.spawn();
    wait_for("all 5 error test subs started", || {
        (1..=5).all(|n| err_swarm.package.join(format!("started-g{n}")).exists())
    });
    for n in 2..=5 {
        std::fs::write(err_swarm.package.join(format!("open-g{n}")), "").expect("open later");
    }
    wait_for("subs 2..=5 moved to ready", || {
        (2..=5).all(|n| !err_swarm.run.join(format!("judge/{n}/work")).exists())
    });
    std::fs::write(err_swarm.package.join("open-g1"), "").expect("open g1");
    let eout = finished(echild);
    assert!(
        eout.status.success(),
        "{}",
        String::from_utf8_lossy(&eout.stderr)
    );
    assert_eq!(err_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(err_swarm.result("1", 2)["failure_reason"], "judge_timeout");
    assert!(
        err_swarm.result("1", 2)["notes"]
            .as_str()
            .expect("notes")
            .contains("recheck.time_limit_seconds")
    );
    assert_eq!(err_swarm.result("1", 3)["failure_reason"], "judge_error");
    assert!(
        err_swarm.result("1", 3)["notes"]
            .as_str()
            .expect("notes")
            .contains("recheck exploded")
    );
    assert_eq!(err_swarm.result("1", 4)["failure_reason"], "judge_error");
    assert_eq!(err_swarm.result("1", 5)["failure_reason"], "judge_refusal");
    assert_judge_dir_empty(&err_swarm);

    let tie_judge = r#"set -f; set -- $(cat answer)
gate=$1
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
if [ "$gate" = "g3" ] && [ -e "$PACKAGE/arm-limit" ]; then
  echo "command limit on 3" >&2
  exit 3
fi
echo "{\"valid\":true,\"measure\":10,\"notes\":\"$gate\"}""#;
    let tie_recheck = r#"touch "$PACKAGE/recheck-started-$SMENOS_SUBMISSION"
until [ -e "$PACKAGE/open-recheck-$SMENOS_SUBMISSION" ]; do sleep 0.02; done
if [ -e "$PACKAGE/arm-limit" ]; then
  echo "recheck limit on $SMENOS_SUBMISSION" >&2
  exit 3
fi
cat "$SMENOS_JUDGMENT""#;

    let tie_swarm = Swarm::new(&[r#"
if [ ! -e submitted ]; then
  touch submitted
  echo 'g1' > answer; submit answer > /dev/null
  echo 'g2' > answer; submit answer > /dev/null
  echo 'g3' > answer; submit answer > /dev/null
  echo 'g4' > answer; submit answer > /dev/null
  idle
fi
await judged 4
exit 1"#])
    .with("judge_concurrency", json!(3))
    .with("max_pending_per_agent", json!(4))
    .judge_json(json!({
        "command": tie_judge,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": tie_recheck,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(tie_swarm.package.join("arm-limit"), "").expect("arm limit");
    let tchild = tie_swarm.spawn();
    wait_for("sub 1, 2, 3 started", || {
        tie_swarm.package.join("started-g1").exists()
            && tie_swarm.package.join("started-g2").exists()
            && tie_swarm.package.join("started-g3").exists()
    });
    std::fs::write(tie_swarm.package.join("open-g2"), "").expect("open g2");
    wait_for("sub 2 in ready", || {
        !tie_swarm.run.join("judge/2/work").exists()
    });
    std::fs::write(tie_swarm.package.join("open-g1"), "").expect("open g1");
    wait_for("sub 2 entered recheck while sub 3 still in command", || {
        tie_swarm.package.join("recheck-started-2").exists()
            && tie_swarm.run.join("judge/3/work").exists()
    });
    std::fs::write(tie_swarm.package.join("open-recheck-2"), "").expect("release recheck 2");
    let tout = finished(tchild);
    assert!(
        tout.status.success(),
        "{}",
        String::from_utf8_lossy(&tout.stderr)
    );
    let tend = tie_swarm.end();
    assert_eq!(tend["reason"], "judge_usage_limit");
    assert_eq!(tend["submission"], 2);
    assert_eq!(tend["output_last_line"], "recheck limit on 2");
    assert_eq!(tie_swarm.result("1", 1)["verdict"], "valid");
    assert!(!tie_swarm.run.join("results/1/2.json").exists());
    assert!(!tie_swarm.run.join("results/1/3.json").exists());
    assert!(!tie_swarm.run.join("results/1/4.json").exists());
    assert_judge_dir_empty(&tie_swarm);

    std::fs::remove_file(tie_swarm.package.join("arm-limit")).expect("clear arm-limit");
    std::fs::write(tie_swarm.package.join("open-g3"), "").expect("open g3");
    std::fs::write(tie_swarm.package.join("open-g4"), "").expect("open g4");
    std::fs::write(tie_swarm.package.join("open-recheck-3"), "").expect("open recheck 3");
    std::fs::write(tie_swarm.package.join("open-recheck-4"), "").expect("open recheck 4");

    let d1 = tie_swarm
        .command("drain")
        .args(["--max-submissions", "1"])
        .stdin(Stdio::null())
        .output()
        .expect("bounded drain 1");
    assert!(
        d1.status.success(),
        "{}",
        String::from_utf8_lossy(&d1.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&d1.stdout),
        "smenos: the run ended: drain_limit\n"
    );
    assert_eq!(tie_swarm.result("1", 2)["verdict"], "valid");
    assert!(!tie_swarm.run.join("results/1/3.json").exists());
    assert_judge_dir_empty(&tie_swarm);

    tie_swarm.continued("agents_ended");
    assert_eq!(tie_swarm.result("1", 3)["verdict"], "valid");
    assert_eq!(tie_swarm.result("1", 4)["verdict"], "valid");
    assert_judge_dir_empty(&tie_swarm);

    let sig_swarm = Swarm::new(&[r#"
echo 'g1' > answer; submit answer > /dev/null
echo 'g2' > answer; submit answer > /dev/null
echo 'g3' > answer; submit answer > /dev/null
idle"#])
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(3))
    .judge_json(json!({
        "command": r#"set -f; set -- $(cat answer)
gate=$1
if [ -e "$PACKAGE/arm-limit" ]; then
  until [ -e "$PACKAGE/fire-limit" ]; do sleep 0.02; done
  echo "limit" >&2
  exit 3
fi
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":10,\"notes\":\"$gate\"}""#,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": tie_recheck,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(sig_swarm.package.join("arm-limit"), "").expect("arm limit");
    let sig_run = sig_swarm.spawn();
    wait_for("3 submissions queued before limit", || {
        sig_swarm.events_named("submission").len() == 3 && sig_swarm.run.join("judge/1").exists()
    });
    std::fs::write(sig_swarm.package.join("fire-limit"), "").expect("fire limit");
    let sig_run_out = finished(sig_run);
    assert!(sig_run_out.status.success());
    assert_eq!(sig_swarm.end()["reason"], "judge_usage_limit");
    std::fs::remove_file(sig_swarm.package.join("arm-limit")).expect("clear arm-limit");
    std::fs::remove_file(sig_swarm.package.join("fire-limit")).expect("clear fire-limit");

    let mut drain_sig = sig_swarm
        .command("drain")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn drain for sigterm");
    wait_for("drain started g1 and g2", || {
        sig_swarm.package.join("started-g1").exists()
            && sig_swarm.package.join("started-g2").exists()
    });
    std::fs::write(sig_swarm.package.join("open-g2"), "").expect("open g2");
    wait_for("g2 in ready and g3 started", || {
        !sig_swarm.run.join("judge/2/work").exists()
            && sig_swarm.package.join("started-g3").exists()
    });
    std::fs::write(sig_swarm.package.join("open-g1"), "").expect("open g1");
    wait_for("g2 entered recheck while g3 in command", || {
        sig_swarm.package.join("recheck-started-2").exists()
    });
    signal(&drain_sig, "TERM");
    let _ = exited(&mut drain_sig);
    std::fs::write(sig_swarm.package.join("open-recheck-2"), "").expect("open recheck 2");
    std::fs::write(sig_swarm.package.join("open-g3"), "").expect("open g3");
    std::fs::write(sig_swarm.package.join("open-recheck-3"), "").expect("open recheck 3");
    wait_for(
        "interrupted drain settled in-flight recheck and judging",
        || sig_swarm.events_named("end").len() == 2,
    );
    assert_eq!(sig_swarm.last_end()["reason"], "interrupted");
    assert_eq!(sig_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(sig_swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(sig_swarm.result("1", 3)["verdict"], "valid");
    assert_judge_dir_empty(&sig_swarm);
}

#[test]
fn judge_proxy_multi_endpoint_validation_refuses_bad_names_collisions_and_overlaps() {
    let base = Swarm::new(&["exit 1"]);
    let auth_dir_a = base.root.join("judge-auth-a");
    let auth_dir_b = base.root.join("judge-auth-b");
    std::fs::create_dir_all(&auth_dir_a).expect("create auth_dir_a");
    std::fs::create_dir_all(&auth_dir_b).expect("create auth_dir_b");
    let valid_auth_a = auth_dir_a.join("a.json");
    let valid_auth_b = auth_dir_b.join("b.json");
    std::fs::write(&valid_auth_a, r#"{"api_key":"sk-a"}"#).expect("write valid_auth_a");
    std::fs::write(&valid_auth_b, r#"{"api_key":"sk-b"}"#).expect("write valid_auth_b");

    let valid_endpoint = |auth: &Path| {
        json!({
            "provider": "openrouter",
            "api_base": "https://openrouter.ai/api/v1",
            "auth_file": auth,
        })
    };

    let bwrap_judge = json!({
        "command": "echo '{\"valid\":true,\"measure\":1}'",
        "sandbox": "bwrap",
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    });

    let err = Swarm::new(&["exit 1"])
        .judge_json(bwrap_judge.clone())
        .with("judge_proxy", json!({}))
        .refused();
    assert!(
        err.contains(
            "judge_proxy has no endpoints; give at least one named endpoint or omit judge_proxy"
        ),
        "{err}"
    );

    let err = Swarm::new(&["exit 1"])
        .judge_json(bwrap_judge.clone())
        .with("judge_proxy", valid_endpoint(&valid_auth_a))
        .refused();
    assert!(
        err.contains("is not a valid run configuration"),
        "legacy flat judge_proxy must be rejected: {err}"
    );

    let too_long = "a".repeat(65);
    for bad_name in ["", "Bad", "../x", "a/b", "-a", "_a", too_long.as_str()] {
        let mut map = serde_json::Map::new();
        map.insert(bad_name.to_owned(), valid_endpoint(&valid_auth_a));
        let err = Swarm::new(&["exit 1"])
            .judge_json(bwrap_judge.clone())
            .with("judge_proxy", Value::Object(map))
            .refused();
        assert!(
            err.contains("judge_proxy"),
            "bad endpoint name {bad_name:?} should be refused: {err}"
        );
    }

    let err = Swarm::new(&["exit 1"])
        .judge_json(bwrap_judge.clone())
        .with(
            "judge_proxy",
            json!({
                "a-b": valid_endpoint(&valid_auth_a),
                "a_b": valid_endpoint(&valid_auth_b),
            }),
        )
        .refused();
    assert!(
        err.contains("a-b") && err.contains("a_b") && err.contains("SMENOS_PROXY_SOCKET_A_B"),
        "expected env-suffix collision error naming both endpoints, got: {err}"
    );

    for (label, second, expected) in [
        (
            "bad-api-base",
            json!({
                "provider": "openrouter",
                "api_base": "ftp://bad.example.com",
                "auth_file": valid_auth_b,
            }),
            "judge_proxy.second.api_base",
        ),
        (
            "auth-base-on-anthropic",
            json!({
                "provider": "anthropic",
                "api_base": "https://api.anthropic.com/v1",
                "auth_base": "https://auth.example.com",
                "auth_file": valid_auth_b,
            }),
            "judge_proxy.second.auth_base",
        ),
        (
            "bad-auth-base",
            json!({
                "provider": "openai-responses",
                "api_base": "https://api.openai.com/v1",
                "auth_base": "https://auth.openai.com#frag",
                "auth_file": valid_auth_b,
            }),
            "judge_proxy.second.auth_base",
        ),
        (
            "relative-auth-file",
            json!({
                "provider": "openrouter",
                "api_base": "https://openrouter.ai/api/v1",
                "auth_file": "rel/auth.json",
            }),
            "judge_proxy.second: auth_file",
        ),
        (
            "zero-timeout",
            json!({
                "provider": "openrouter",
                "api_base": "https://openrouter.ai/api/v1",
                "auth_file": valid_auth_b,
                "timeout_seconds": 0,
            }),
            "judge_proxy.second.timeout_seconds",
        ),
        (
            "unknown-field",
            json!({
                "provider": "openrouter",
                "api_base": "https://openrouter.ai/api/v1",
                "auth_file": valid_auth_b,
                "bogus": 1,
            }),
            "unknown field `bogus`",
        ),
    ] {
        let err = Swarm::new(&["exit 1"])
            .judge_json(bwrap_judge.clone())
            .with(
                "judge_proxy",
                json!({
                    "first": valid_endpoint(&valid_auth_a),
                    "second": second,
                }),
            )
            .refused();
        assert!(
            err.contains(expected),
            "case {label}: expected {expected:?} in {err}"
        );
    }

    let err = Swarm::new(&["exit 1"])
        .judge_json(json!({
            "command": "echo '{\"valid\":true,\"measure\":1}'",
            "sandbox": "none",
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }))
        .with(
            "judge_proxy",
            json!({
                "first": valid_endpoint(&valid_auth_a),
                "second": valid_endpoint(&valid_auth_b),
            }),
        )
        .refused();
    assert!(
        err.contains("judge_proxy requires judge sandbox \"bwrap\""),
        "{err}"
    );

    let err = Swarm::new(&["exit 1"])
        .judge_json(json!({
            "verify": {
                "command": "true",
                "sandbox": "none",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            },
            "command": "echo '{\"valid\":true,\"measure\":1}'",
            "sandbox": "bwrap",
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }))
        .with(
            "judge_proxy",
            json!({
                "first": valid_endpoint(&valid_auth_a),
                "second": valid_endpoint(&valid_auth_b),
            }),
        )
        .refused();
    assert!(err.contains("unknown field `verify`"), "{err}");

    let in_pkg = Swarm::new(&["exit 1"]).judge_json(bwrap_judge.clone());
    let pkg_auth = in_pkg.package.join("second-auth.json");
    std::fs::write(&pkg_auth, r#"{"api_key":"sk-pkg"}"#).expect("write pkg auth");
    let err = in_pkg
        .with(
            "judge_proxy",
            json!({
                "first": valid_endpoint(&valid_auth_a),
                "second": valid_endpoint(&pkg_auth),
            }),
        )
        .refused();
    assert!(
        err.contains("judge_proxy.second") && err.contains("overlaps the package directory"),
        "{err}"
    );

    let in_run = Swarm::new(&["exit 1"]).judge_json(bwrap_judge);
    let run_auth = in_run.run.join("second-auth.json");
    std::fs::write(&run_auth, r#"{"api_key":"sk-run"}"#).expect("write run auth");
    let err = in_run
        .with(
            "judge_proxy",
            json!({
                "first": valid_endpoint(&valid_auth_a),
                "second": valid_endpoint(&run_auth),
            }),
        )
        .refused();
    assert!(
        err.contains("judge_proxy.second") && err.contains("overlaps the run directory"),
        "{err}"
    );
}

#[test]
fn judge_proxy_multi_endpoint_routes_providers_recheck_default_and_isolates_sandboxes() {
    let openai_api = MockHttpServer::start("openai-a-server", false);
    let anthropic_api = MockHttpServer::start("haiku-server", false);
    let openrouter_api = MockHttpServer::start("or-1-server", false);

    let future_exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        + 3600;

    let agent_script = r#"
set -eu
if [ -e /run/smenos-proxy ]; then
  echo "judge proxy dir visible in agent" >&2
  exit 2
fi
python3 - <<'PY'
import os, sys
leaked = [k for k in os.environ if k == "SMENOS_PROXY_SOCKET" or k == "SMENOS_PROXY_SOCKETS" or k.startswith("SMENOS_PROXY_SOCKET_")]
if leaked:
    sys.stderr.write(f"proxy env leaked to agent: {leaked}\n")
    sys.exit(2)
PY
echo 10 > answer; submit answer > /dev/null
echo 20 > answer; submit answer > /dev/null
await judged 2
exit 1
"#;

    let swarm = Swarm::new(&[agent_script]);
    let auth_openai_dir = swarm.root.join("judge-auth-openai");
    let auth_haiku_dir = swarm.root.join("judge-auth-haiku");
    let auth_or_dir = swarm.root.join("judge-auth-or");
    std::fs::create_dir_all(&auth_openai_dir).expect("create auth_openai_dir");
    std::fs::create_dir_all(&auth_haiku_dir).expect("create auth_haiku_dir");
    std::fs::create_dir_all(&auth_or_dir).expect("create auth_or_dir");
    let auth_openai = auth_openai_dir.join("openai.json");
    let auth_haiku = auth_haiku_dir.join("anthropic.json");
    let auth_or = auth_or_dir.join("openrouter.json");
    std::fs::write(
        &auth_openai,
        json!({
            "access_token": "tok-openai-a",
            "refresh_token": "rt-a",
            "client_id": "cid-a",
            "expires_at": future_exp,
        })
        .to_string(),
    )
    .expect("write auth_openai");
    std::fs::write(&auth_haiku, r#"{"api_key":"tok-haiku-anthropic"}"#).expect("write auth_haiku");
    std::fs::write(&auth_or, r#"{"api_key":"tok-or-1-key"}"#).expect("write auth_or");

    std::fs::write(
        swarm.package.join("auth_paths"),
        format!(
            "{}\n{}\n{}\n",
            auth_openai.display(),
            auth_haiku.display(),
            auth_or.display()
        ),
    )
    .expect("write auth_paths");

    let probe_py = r#"
import http.client, json, os, socket, sys

assert "SMENOS_PROXY_SOCKET" not in os.environ, f"unexpected SMENOS_PROXY_SOCKET={os.environ.get('SMENOS_PROXY_SOCKET')!r}"
assert "SMENOS_PROXY_SOCKET_POISON" not in os.environ, "poisoned env leaked"
expected_map = {
    "haiku": "/run/smenos-proxy/haiku.sock",
    "openai_a": "/run/smenos-proxy/openai_a.sock",
    "or-1": "/run/smenos-proxy/or-1.sock",
}
assert os.environ["SMENOS_PROXY_SOCKET_OPENAI_A"] == expected_map["openai_a"]
assert os.environ["SMENOS_PROXY_SOCKET_HAIKU"] == expected_map["haiku"]
assert os.environ["SMENOS_PROXY_SOCKET_OR_1"] == expected_map["or-1"]
raw_sockets = os.environ["SMENOS_PROXY_SOCKETS"]
assert raw_sockets == json.dumps(expected_map, separators=(",", ":"), sort_keys=True), raw_sockets
assert not os.path.exists("/run/smenos-proxy.sock")

for p in open("/package/auth_paths").read().splitlines():
    assert not os.path.exists(p), f"auth file visible inside bwrap: {p}"

for path in expected_map.values():
    try:
        os.chmod(path, 0)
        raise AssertionError(f"socket chmod succeeded: {path}")
    except OSError:
        pass
try:
    open("/run/smenos-proxy/forged.sock", "w").close()
    raise AssertionError("created file in /run/smenos-proxy")
except OSError:
    pass

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, sock_path):
        super().__init__("localhost", timeout=5)
        self._sock_path = sock_path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(self._sock_path)
        self.sock = s

def call(sock_path, path, tag):
    c = UnixHTTP(sock_path)
    body = json.dumps({"tag": tag}).encode()
    c.request("POST", path, body=body, headers={"Content-Type": "application/json", "Authorization": "Bearer spoofed"})
    r = c.getresponse()
    data = r.read()
    c.close()
    return r.status, data

for sock_path, bad_path in [
    (expected_map["openai_a"], "/messages"),
    (expected_map["haiku"], "/responses"),
    (expected_map["or-1"], "/responses"),
]:
    st, _ = call(sock_path, bad_path, "bad")
    assert st == 403, f"expected 403 on {sock_path} {bad_path}, got {st}"

servers = []
for sock_path, good_path, expected_server in [
    (expected_map["openai_a"], "/responses", "openai-a-server"),
    (expected_map["haiku"], "/messages", "haiku-server"),
    (expected_map["or-1"], "/chat/completions", "or-1-server"),
]:
    st, data = call(sock_path, good_path, stage_tag)
    assert st == 200, f"expected 200 on {sock_path} {good_path}, got {st}: {data!r}"
    parsed = json.loads(data.decode())
    assert parsed["server"] == expected_server, parsed
    servers.append(parsed["server"])
"#;

    let judge_cmd = format!(
        r#"
set -eu
orig=$(cat answer)
touch started
if [ "$SMENOS_SUBMISSION" = "1" ]; then
  until [ -e "$PACKAGE/open-1" ]; do sleep 0.02; done
fi
python3 - <<'PY'
import os
stage_tag = "command-" + os.environ["SMENOS_SUBMISSION"]
{probe_py}
print(json.dumps({{"valid": True, "measure": float(open("answer").read().strip()), "notes": "cmd:" + ",".join(servers)}}))
PY
"#
    );

    let recheck_cmd = format!(
        r#"
set -eu
python3 - <<'PY'
import os
stage_tag = "recheck-" + os.environ["SMENOS_SUBMISSION"]
{probe_py}
j = json.load(open(os.environ["SMENOS_JUDGMENT"]))
j["notes"] = "recheck:" + ",".join(servers)
print(json.dumps(j))
PY
"#
    );

    let swarm = swarm
        .with("sandbox", json!("bwrap"))
        .with("judge_concurrency", json!(2))
        .with("max_pending_per_agent", json!(2))
        .with(
            "judge_proxy",
            json!({
                "openai_a": {
                    "provider": "openai-responses",
                    "api_base": format!("http://127.0.0.1:{}/v1", openai_api.port),
                    "auth_file": auth_openai,
                },
                "haiku": {
                    "provider": "anthropic",
                    "api_base": format!("http://127.0.0.1:{}/v1", anthropic_api.port),
                    "auth_file": auth_haiku,
                },
                "or-1": {
                    "provider": "openrouter",
                    "api_base": format!("http://127.0.0.1:{}/api/v1", openrouter_api.port),
                    "auth_file": auth_or,
                },
            }),
        )
        .judge_json(json!({
            "command": judge_cmd,
            "sandbox": "bwrap",
            "mount_results": true,
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
            "recheck": {
                "command": recheck_cmd,
                "time_limit_seconds": 30,
                "memory_bytes": 134217728,
            },
        }));

    swarm.config_write();
    let child = swarm
        .command("run")
        .env("SMENOS_PROXY_SOCKET", "/tmp/poison-default.sock")
        .env("SMENOS_PROXY_SOCKETS", r#"{"poison":"/tmp/poison.sock"}"#)
        .env("SMENOS_PROXY_SOCKET_POISON", "/tmp/poison.sock")
        .env("SMENOS_PROXY_SOCKET_HAIKU", "/tmp/poison-haiku.sock")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn multi-endpoint run");
    wait_for("sub 1 started and sub 2 buffered for recheck", || {
        swarm.run.join("judge/1/work/started").exists()
            && swarm.run.join("judge/2").is_dir()
            && !swarm.run.join("judge/2/work").exists()
    });
    std::fs::write(swarm.package.join("open-1"), "").expect("open sub 1");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert_eq!(
        swarm.result("1", 1)["notes"],
        "cmd:openai-a-server,haiku-server,or-1-server"
    );
    assert_eq!(
        swarm.result("1", 2)["notes"],
        "recheck:openai-a-server,haiku-server,or-1-server"
    );
    assert_eq!(swarm.events_named("recheck").len(), 1);

    let oa_reqs = openai_api.requests();
    assert_eq!(oa_reqs.len(), 3, "{oa_reqs:?}");
    assert!(
        oa_reqs
            .iter()
            .all(|r| r.2.as_deref() == Some("Bearer tok-openai-a")),
        "{oa_reqs:?}"
    );
    let fb_reqs = anthropic_api.raw_requests();
    assert_eq!(fb_reqs.len(), 3, "{fb_reqs:?}");
    assert!(
        fb_reqs.iter().all(|r| {
            r.1.get("x-api-key").map(String::as_str) == Some("tok-haiku-anthropic")
                && !r.1.contains_key("authorization")
        }),
        "{fb_reqs:?}"
    );
    let or_reqs = openrouter_api.requests();
    assert_eq!(or_reqs.len(), 3, "{or_reqs:?}");
    assert!(
        or_reqs
            .iter()
            .all(|r| r.2.as_deref() == Some("Bearer tok-or-1-key")),
        "{or_reqs:?}"
    );
    assert_judge_dir_empty(&swarm);

    let long_name = "e".repeat(64);
    let long_env = format!("SMENOS_PROXY_SOCKET_{}", "E".repeat(64));
    let long_inside = format!("/run/smenos-proxy/{long_name}.sock");
    let with_default_cmd = format!(
        r#"
set -eu
test "$SMENOS_PROXY_SOCKET" = "/run/smenos-proxy/default.sock"
test "$SMENOS_PROXY_SOCKET_DEFAULT" = "/run/smenos-proxy/default.sock"
test "$SMENOS_PROXY_SOCKET_HAIKU" = "/run/smenos-proxy/haiku.sock"
python3 - <<'PY'
import http.client, json, os, socket
expected = {{
    "default": "/run/smenos-proxy/default.sock",
    "{long_name}": "{long_inside}",
    "haiku": "/run/smenos-proxy/haiku.sock",
}}
assert os.environ["{long_env}"] == "{long_inside}"
assert json.loads(os.environ["SMENOS_PROXY_SOCKETS"]) == expected
class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, p):
        super().__init__("localhost", timeout=5)
        self._p = p
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(self._p)
        self.sock = s
for sock_path, api_path, srv in [
    (os.environ["SMENOS_PROXY_SOCKET"], "/chat/completions", "or-1-server"),
    (os.environ["SMENOS_PROXY_SOCKET_HAIKU"], "/messages", "haiku-server"),
    (os.environ["{long_env}"], "/responses", "openai-a-server"),
]:
    c = UnixHTTP(sock_path)
    c.request("POST", api_path, body=b"{{}}", headers={{"Content-Type": "application/json"}})
    r = c.getresponse()
    body = json.loads(r.read().decode())
    c.close()
    assert r.status == 200 and body["server"] == srv, (r.status, body)
print(json.dumps({{"valid": True, "measure": 1, "notes": "default-and-64char-ok"}}))
PY
"#
    );
    let mut proxy_with_default = serde_json::Map::new();
    proxy_with_default.insert(
        "default".to_owned(),
        json!({
            "provider": "openrouter",
            "api_base": format!("http://127.0.0.1:{}/api/v1", openrouter_api.port),
            "auth_file": auth_or,
        }),
    );
    proxy_with_default.insert(
        "haiku".to_owned(),
        json!({
            "provider": "anthropic",
            "api_base": format!("http://127.0.0.1:{}/v1", anthropic_api.port),
            "auth_file": auth_haiku,
        }),
    );
    proxy_with_default.insert(
        long_name,
        json!({
            "provider": "openai-responses",
            "api_base": format!("http://127.0.0.1:{}/v1", openai_api.port),
            "auth_file": auth_openai,
        }),
    );
    let default_swarm = Swarm::new(&["echo 1 > a; submit a > /dev/null; await judged 1; exit 1"])
        .with("sandbox", json!("bwrap"))
        .with("judge_proxy", Value::Object(proxy_with_default))
        .judge_json(json!({
            "command": with_default_cmd,
            "sandbox": "bwrap",
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        }));
    default_swarm.ended("agents_ended");
    assert_eq!(
        default_swarm.result("1", 1)["notes"],
        "default-and-64char-ok"
    );

    let scrub_check = r#"python3 - <<'PY'
import os, sys
leaked = [k for k in os.environ if k == "SMENOS_PROXY_SOCKET" or k == "SMENOS_PROXY_SOCKETS" or k.startswith("SMENOS_PROXY_SOCKET_")]
if leaked:
    sys.stderr.write(f"poisoned proxy env leaked: {leaked}\n")
    sys.exit(2)
PY"#;
    let unsandboxed_swarm = Swarm::new(&[&format!(
        "{scrub_check}\necho 1 > a; submit a > /dev/null; await judged 1; exit 1"
    )])
    .with("sandbox", json!("none"))
    .judge_json(json!({
        "command": format!("{scrub_check}\necho '{{\"valid\":true,\"measure\":1,\"notes\":\"scrubbed\"}}'"),
        "sandbox": "none",
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 15,
        "memory_bytes": 134217728,
    }));
    unsandboxed_swarm.config_write();
    let scrub_out = finished(
        unsandboxed_swarm
            .command("run")
            .env("SMENOS_PROXY_SOCKET", "/tmp/poison.sock")
            .env("SMENOS_PROXY_SOCKETS", r#"{"a":"/tmp/poison.sock"}"#)
            .env("SMENOS_PROXY_SOCKET_POISON", "/tmp/poison.sock")
            .env("SMENOS_PROXY_SOCKET_DEFAULT", "/tmp/poison.sock")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn unsandboxed scrub run"),
    );
    assert!(
        scrub_out.status.success(),
        "{}",
        String::from_utf8_lossy(&scrub_out.stderr)
    );
    assert_eq!(unsandboxed_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(unsandboxed_swarm.result("1", 1)["notes"], "scrubbed");
}

#[test]
fn judge_proxy_multi_endpoint_drain_continue_and_concurrent_refresh_lock() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, atomic::AtomicUsize};

    let refresh_listener = TcpListener::bind("127.0.0.1:0").expect("bind refresh");
    let refresh_port = refresh_listener.local_addr().expect("refresh addr").port();
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let refresh_calls_bg = Arc::clone(&refresh_calls);
    std::thread::spawn(move || {
        for incoming in refresh_listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let count = refresh_calls_bg.fetch_add(1, Ordering::SeqCst) + 1;
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let mut content_length = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = h.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_length];
            if content_length > 0 {
                let _ = reader.read_exact(&mut body);
            }
            let payload = json!({
                "access_token": format!("refreshed-shared-token-{count}"),
                "refresh_token": format!("refreshed-rt-{count}"),
                "expires_in": 3600,
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let api_1 = MockHttpServer::start("acct-1-api", false);
    let api_2 = MockHttpServer::start("acct-2-api", false);

    let concurrent_judge = r#"python3 - <<'PY'
import http.client, json, os, socket, threading

s1 = os.environ["SMENOS_PROXY_SOCKET_ACCT_1"]
s2 = os.environ["SMENOS_PROXY_SOCKET_ACCT_2"]
barrier = threading.Barrier(8)
errors = []
servers = []
lock = threading.Lock()

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, p):
        super().__init__("localhost", timeout=10)
        self._p = p
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(10)
        s.connect(self._p)
        self.sock = s

def worker(sock_path, expected):
    try:
        barrier.wait()
        c = UnixHTTP(sock_path)
        c.request("POST", "/responses", body=b"{}", headers={"Content-Type": "application/json"})
        r = c.getresponse()
        body = json.loads(r.read().decode())
        c.close()
        if r.status != 200 or body.get("server") != expected:
            with lock:
                errors.append((sock_path, r.status, body))
        else:
            with lock:
                servers.append(body["server"])
    except Exception as exc:
        with lock:
            errors.append((sock_path, repr(exc)))

threads = []
for i in range(4):
    threads.append(threading.Thread(target=worker, args=(s1, "acct-1-api")))
    threads.append(threading.Thread(target=worker, args=(s2, "acct-2-api")))
for t in threads:
    t.start()
for t in threads:
    t.join()
assert not errors, f"concurrent refresh errors: {errors}"
assert len(servers) == 8, servers
print(json.dumps({"valid": True, "measure": 1, "notes": "concurrent-refresh-ok"}))
PY"#;

    let refresh_swarm = Swarm::new(&["echo 1 > a; submit a > /dev/null; await judged 1; exit 1"]);
    let shared_auth_dir = refresh_swarm.root.join("shared-oauth");
    std::fs::create_dir_all(&shared_auth_dir).expect("create shared_auth_dir");
    let shared_auth = shared_auth_dir.join("openai.json");
    std::fs::write(
        &shared_auth,
        json!({
            "access_token": "expired-shared-token",
            "refresh_token": "old-shared-rt",
            "client_id": "cid-shared",
            "expires_at": 1,
        })
        .to_string(),
    )
    .expect("write shared_auth");
    let refresh_swarm = refresh_swarm
        .with("sandbox", json!("bwrap"))
        .with(
            "judge_proxy",
            json!({
                "acct_1": {
                    "provider": "openai-responses",
                    "api_base": format!("http://127.0.0.1:{}/v1", api_1.port),
                    "auth_base": format!("http://127.0.0.1:{refresh_port}"),
                    "auth_file": shared_auth,
                },
                "acct_2": {
                    "provider": "openai-responses",
                    "api_base": format!("http://127.0.0.1:{}/v1", api_2.port),
                    "auth_base": format!("http://127.0.0.1:{refresh_port}"),
                    "auth_file": shared_auth,
                },
            }),
        )
        .judge_json(json!({
            "command": concurrent_judge,
            "sandbox": "bwrap",
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        }));
    refresh_swarm.ended("agents_ended");
    assert_eq!(
        refresh_swarm.result("1", 1)["notes"],
        "concurrent-refresh-ok"
    );
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    let r1 = api_1.requests();
    let r2 = api_2.requests();
    assert_eq!(r1.len(), 4, "{r1:?}");
    assert_eq!(r2.len(), 4, "{r2:?}");
    assert!(
        r1.iter()
            .chain(r2.iter())
            .all(|req| req.2.as_deref() == Some("Bearer refreshed-shared-token-1")),
        "expected every concurrent request to use the single refreshed token"
    );
    let saved_auth: Value =
        serde_json::from_str(&read(&shared_auth)).expect("read refreshed shared auth");
    assert_eq!(saved_auth["access_token"], "refreshed-shared-token-1");

    let haiku_api = MockHttpServer::start("haiku-dc", false);
    let or_api = MockHttpServer::start("or-dc", false);
    let extra_api = MockHttpServer::start("extra-dc", false);

    let dc_judge = r#"
set -eu
if [ -e /package/judge-limit ]; then
  echo "judge limit hit" >&2
  exit 3
fi
python3 - <<'PY'
import http.client, json, os, socket
sockets = json.loads(os.environ["SMENOS_PROXY_SOCKETS"])
class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, p):
        super().__init__("localhost", timeout=5)
        self._p = p
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(self._p)
        self.sock = s
hits = []
for name, path in sorted(sockets.items()):
    api_path = "/messages" if name == "haiku" else "/chat/completions"
    c = UnixHTTP(path)
    c.request("POST", api_path, body=b"{}", headers={"Content-Type": "application/json"})
    r = c.getresponse()
    body = json.loads(r.read().decode())
    c.close()
    assert r.status == 200, (name, r.status, body)
    hits.append(f"{name}:{body['server']}")
print(json.dumps({"valid": True, "measure": float(open("answer").read().strip()), "notes": ",".join(hits)}))
PY
"#;

    let dc_swarm = Swarm::new(&[r#"
if [ ! -e submitted ]; then
  touch submitted
  echo 5 > answer; submit answer > /dev/null
  echo 3 > answer; submit answer > /dev/null
  idle
fi
await judged 2
exit 1"#])
    .with("sandbox", json!("bwrap"))
    .with("max_pending_per_agent", json!(2))
    .judge_json(json!({
        "command": dc_judge,
        "sandbox": "bwrap",
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 134217728,
    }));
    let dc_auth_dir = dc_swarm.root.join("dc-auth");
    std::fs::create_dir_all(&dc_auth_dir).expect("create dc_auth_dir");
    let dc_haiku_auth = dc_auth_dir.join("haiku.json");
    let dc_or_auth = dc_auth_dir.join("or.json");
    let dc_extra_auth = dc_auth_dir.join("extra.json");
    std::fs::write(&dc_haiku_auth, r#"{"api_key":"tok-dc-haiku"}"#).expect("write dc_haiku_auth");
    std::fs::write(&dc_or_auth, r#"{"api_key":"tok-dc-or"}"#).expect("write dc_or_auth");
    std::fs::write(&dc_extra_auth, r#"{"api_key":"tok-dc-extra"}"#).expect("write dc_extra_auth");

    let dc_swarm = dc_swarm.with(
        "judge_proxy",
        json!({
            "haiku": {
                "provider": "anthropic",
                "api_base": format!("http://127.0.0.1:{}/v1", haiku_api.port),
                "auth_file": dc_haiku_auth,
            },
            "or-1": {
                "provider": "openrouter",
                "api_base": format!("http://127.0.0.1:{}/api/v1", or_api.port),
                "auth_file": dc_or_auth,
            },
        }),
    );

    std::fs::write(dc_swarm.package.join("judge-limit"), "limit\n").expect("set limit");
    dc_swarm.ended("judge_usage_limit");
    std::fs::remove_file(dc_swarm.package.join("judge-limit")).expect("clear limit");

    let saved_agent_auth = read(&dc_swarm.root.join("auth/auth.json"));
    std::fs::remove_dir_all(dc_swarm.root.join("auth")).expect("remove agent auth for drain");

    let drain_out = dc_swarm
        .command("drain")
        .args(["--max-submissions", "1"])
        .stdin(Stdio::null())
        .output()
        .expect("run multi-endpoint drain");
    assert!(
        drain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain_out.stdout),
        "smenos: the run ended: drain_limit\n"
    );
    assert_eq!(
        dc_swarm.result("1", 1)["notes"],
        "haiku:haiku-dc,or-1:or-dc"
    );
    assert!(!dc_swarm.run.join("results/1/2.json").exists());

    std::fs::create_dir_all(dc_swarm.root.join("auth")).expect("recreate agent auth dir");
    std::fs::write(dc_swarm.root.join("auth/auth.json"), saved_agent_auth)
        .expect("restore agent auth");
    let dc_swarm = dc_swarm.with(
        "judge_proxy",
        json!({
            "haiku": {
                "provider": "anthropic",
                "api_base": format!("http://127.0.0.1:{}/v1", haiku_api.port),
                "auth_file": dc_haiku_auth,
            },
            "extra": {
                "provider": "openrouter",
                "api_base": format!("http://127.0.0.1:{}/api/v1", extra_api.port),
                "auth_file": dc_extra_auth,
            },
        }),
    );
    dc_swarm.continued("agents_ended");
    assert_eq!(
        dc_swarm.result("1", 2)["notes"],
        "extra:extra-dc,haiku:haiku-dc"
    );
    assert!(
        extra_api
            .requests()
            .iter()
            .all(|r| r.2.as_deref() == Some("Bearer tok-dc-extra"))
    );
}

fn collect_files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("read snapshot dir")
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        let meta = std::fs::symlink_metadata(&path).expect("metadata");
        assert!(
            !meta.file_type().is_symlink(),
            "snapshot tree must not contain symlinks: {}",
            path.display()
        );
        if meta.file_type().is_dir() {
            collect_files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[test]
fn immutable_per_part_snapshots_across_run_continue_drain_redact_secrets_and_stay_unmounted() {
    let judge_cmd = r#"if [ -e /package/judge-limit ]; then
  echo "judge limit" >&2
  exit 3
fi
if [ -e "$SMENOS_HOST_PARTS_PROBE" ]; then
  echo '{"valid":false,"notes":"parts leaked into judge"}'
  exit 0
fi
echo '{"valid":true,"measure":5,"notes":"ok"}'"#;

    let swarm = Swarm::new(&[
        r#"
echo start >> starts
if [ -e "$SMENOS_RUN/parts" ]; then
  echo "parts visible in agent" > leaked_parts
  exit 9
fi
ls "$SMENOS_RUN" > seen_root
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 5 > answer
  submit answer > sub1 || exit 2
  idle
fi
exit 1"#,
        r#"
if [ -e "$SMENOS_RUN/parts" ]; then
  echo "parts visible in agent 2" > leaked_parts
  exit 9
fi
exit 1"#,
        r#"
if [ -e "$SMENOS_RUN/parts" ]; then
  echo "parts visible in agent 3" > leaked_parts
  exit 9
fi
exit 0"#,
    ]);

    let probe_judge_cmd = judge_cmd.replace(
        "$SMENOS_HOST_PARTS_PROBE",
        &swarm
            .run
            .join("parts/1/snapshot.json")
            .display()
            .to_string(),
    );
    let judge_json_v1 = json!({
        "command": probe_judge_cmd,
        "sandbox": "bwrap",
        "mount_results": true,
        "preflight": {
            "command": "test -f answer",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
        "recheck": {
            "command": "cat \"$SMENOS_JUDGMENT\"",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    });

    let op_path = swarm.root.join("operating_principle.md");
    std::fs::write(&op_path, "Operating principle v1.\n").expect("write op v1");
    let brief_a = swarm.brief("explorer-a.md", b"Explorer A v1.\n");
    let brief_b = swarm.brief("explorer-b.md", b"Explorer B v1.\n");
    let scout_brief = swarm.brief("scout-role.md", b"Scout role v1.\n");

    let role_auth_dir = swarm.root.join("role-secret-auth");
    std::fs::create_dir_all(&role_auth_dir).expect("create role auth dir");
    let role_auth = role_auth_dir.join("role-secret.json");
    std::fs::write(&role_auth, r#"{"api_key":"sk-role-secret-token"}"#).expect("write role auth");

    let judge_auth_dir = swarm.root.join("judge-secret-auth");
    std::fs::create_dir_all(&judge_auth_dir).expect("create judge auth dir");
    let judge_auth = judge_auth_dir.join("judge-secret.json");
    std::fs::write(&judge_auth, r#"{"api_key":"sk-judge-secret-token"}"#)
        .expect("write judge auth");

    let secret_auth_base = "http://auth-secret-base.invalid";
    let swarm = swarm
        .judge_json(judge_json_v1.clone())
        .with("sandbox", json!("bwrap"))
        .with("auth_base", json!(secret_auth_base))
        .with("continue_minutes_min", json!(2.0))
        .with("operating_principle", json!(&op_path))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "http://judge-upstream.invalid/api/v1",
                    "auth_file": &judge_auth,
                    "timeout_seconds": 45,
                },
            }),
        )
        .with(
            "roles",
            json!([
                {
                    "name": "explorer",
                    "count": 1,
                    "brief": &brief_a,
                    "model": "model-exp-a",
                    "reasoning_effort": "medium",
                    "prices": { "input": 3.0, "cached_input": 1.5, "output": 6.0 },
                },
                {
                    "name": "explorer",
                    "count": 1,
                    "brief": &brief_b,
                    "provider": "openrouter",
                    "model": "model-exp-b",
                    "api_base": "http://openrouter.invalid/api/v1",
                    "auth_file": &role_auth,
                    "max_output_tokens": 2048,
                    "prices": { "input": 4.0, "cached_input": 2.0, "output": 8.0 },
                },
                {
                    "name": "scout",
                    "count": 1,
                    "brief": &scout_brief,
                    "model": "scout-model-1",
                    "reasoning_effort": "high",
                    "allow_host_network": true,
                    "prices": { "input": 0.0, "cached_input": 0.0, "output": 0.0 },
                },
            ]),
        );

    std::fs::write(swarm.package.join("judge-limit"), "limit\n").expect("enable judge limit");
    swarm.ended("judge_usage_limit");
    assert!(!swarm.work(1, "leaked_parts").exists());
    assert!(!swarm.work(2, "leaked_parts").exists());
    assert!(!swarm.work(3, "leaked_parts").exists());
    assert!(
        !read(&swarm.work(1, "seen_root")).contains("parts"),
        "parts must not appear in bwrap SMENOS_RUN"
    );

    let starts = swarm.events_named("start");
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["part"], 1);

    let part1 = swarm.run.join("parts/1");
    let snap1_path = part1.join("snapshot.json");
    let snap1_meta = std::fs::symlink_metadata(&snap1_path).expect("snap1 metadata");
    assert_eq!(snap1_meta.permissions().mode() & 0o777, 0o600);
    let snap1_text_before = read(&snap1_path);
    let snap1: Value = serde_json::from_str(&snap1_text_before).expect("snap1 json");
    assert_eq!(snap1["part"], 1);
    assert_eq!(snap1["at"], starts[0]["at"]);
    assert_eq!(snap1["mode"], "run");
    assert_eq!(snap1["package"], swarm.package.display().to_string());
    assert_eq!(snap1["agents"], 3);
    assert_eq!(snap1["budget_dollars"], BUDGET_DOLLARS);
    assert_eq!(snap1["isolated"], false);
    assert_eq!(snap1["max_pending_per_agent"], 1);
    assert!(snap1.get("sharing").is_none());
    assert_eq!(snap1["sandbox"], "bwrap");
    assert_eq!(snap1["judge"]["sandbox"], "bwrap");
    assert_eq!(snap1["judge"]["mount_results"], true);
    assert_eq!(
        snap1["judge"]["objective"],
        json!({"kind": "single-direction", "direction": "lower"})
    );
    assert_eq!(snap1["judge"]["preflight"]["time_limit_seconds"], 30);
    assert!(snap1["judge"].get("verify").is_none());
    assert_eq!(snap1["judge"]["recheck"]["time_limit_seconds"], 30);
    assert_eq!(
        snap1["judge"]["proxy_endpoints"],
        json!([{
            "name": "default",
            "provider": "openrouter",
            "api_base": "http://judge-upstream.invalid/api/v1",
            "timeout_seconds": 45,
        }])
    );

    let roles1 = snap1["roles_and_agents"].as_array().expect("roles array");
    assert_eq!(roles1.len(), 3);
    assert_eq!(roles1[0]["agent"], 1);
    assert_eq!(roles1[0]["role"], "explorer");
    assert_eq!(roles1[0]["provider"], "openai-responses");
    assert_eq!(roles1[0]["model"], "model-exp-a");
    assert_eq!(roles1[0]["reasoning_effort"], "medium");
    assert!(roles1[0].get("mount_results").is_none());
    assert_eq!(roles1[0]["allow_host_network"], false);
    assert_eq!(
        roles1[0]["prices"],
        json!({"input": 3.0, "cached_input": 1.5, "output": 6.0})
    );
    let brief1_rel = roles1[0]["brief_snapshot"].as_str().expect("brief 1");
    assert_eq!(read(&part1.join(brief1_rel)), "Explorer A v1.\n");

    assert_eq!(roles1[1]["agent"], 2);
    assert_eq!(roles1[1]["role"], "explorer");
    assert_eq!(roles1[1]["provider"], "openrouter");
    assert_eq!(roles1[1]["model"], "model-exp-b");
    assert_eq!(roles1[1]["max_output_tokens"], 2048);
    let brief2_rel = roles1[1]["brief_snapshot"].as_str().expect("brief 2");
    assert_ne!(brief1_rel, brief2_rel);
    assert_eq!(read(&part1.join(brief2_rel)), "Explorer B v1.\n");

    assert_eq!(roles1[2]["agent"], 3);
    assert_eq!(roles1[2]["role"], "scout");
    assert_eq!(roles1[2]["provider"], "openai-responses");
    assert_eq!(roles1[2]["model"], "scout-model-1");
    assert_eq!(roles1[2]["reasoning_effort"], "high");
    assert_eq!(roles1[2]["allow_host_network"], true);
    let brief3_rel = roles1[2]["brief_snapshot"].as_str().expect("brief 3");
    assert_eq!(read(&part1.join(brief3_rel)), "Scout role v1.\n");

    assert_eq!(read(&part1.join("problem.md")), PROBLEM);
    assert_eq!(read(&part1.join("judge.json")), judge_json_v1.to_string());
    assert_eq!(read(&part1.join("agent_prompt.md")), PROMPT);
    assert_eq!(
        read(&part1.join("operating_principle.md")),
        "Operating principle v1.\n"
    );

    let forbidden_needles = [
        "auth_file",
        "auth_base",
        secret_auth_base,
        &swarm.root.join("auth/auth.json").display().to_string(),
        &role_auth.display().to_string(),
        &judge_auth.display().to_string(),
        "sk-role-secret-token",
        "sk-judge-secret-token",
    ];
    let mut part1_files = Vec::new();
    collect_files_under(&part1, &mut part1_files);
    for file in &part1_files {
        let body = read(file);
        for needle in forbidden_needles {
            assert!(
                !body.contains(needle),
                "secret or credential path {needle:?} leaked into {}",
                file.display()
            );
        }
    }

    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear judge limit");
    let drain_out = swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("run drain");
    assert!(
        drain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));

    let starts = swarm.events_named("start");
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[1]["part"], 2);
    let snap2: Value =
        serde_json::from_str(&read(&swarm.run.join("parts/2/snapshot.json"))).expect("snap2");
    assert_eq!(snap2["part"], 2);
    assert_eq!(snap2["at"], starts[1]["at"]);
    assert_eq!(snap2["mode"], "drain");

    std::fs::write(swarm.package.join("problem.md"), "Updated problem v2.\n")
        .expect("update problem");
    std::fs::write(swarm.root.join("prompt.md"), "Updated prompt v2.\n").expect("update prompt");
    std::fs::write(&op_path, "Operating principle v2.\n").expect("update op");
    std::fs::write(&brief_a, "Explorer A v2.\n").expect("update brief a");
    let mut judge_json_v2 = judge_json_v1.clone();
    judge_json_v2["time_limit_seconds"] = json!(45);
    let swarm = swarm
        .judge_json(judge_json_v2.clone())
        .with("budget_dollars", json!(25.0))
        .with("continue_message", json!("Focus on v2."));
    swarm.continued("agents_finished");

    let starts = swarm.events_named("start");
    assert_eq!(starts.len(), 3);
    assert_eq!(starts[2]["part"], 3);

    let part3 = swarm.run.join("parts/3");
    let snap3: Value = serde_json::from_str(&read(&part3.join("snapshot.json"))).expect("snap3");
    assert_eq!(snap3["part"], 3);
    assert_eq!(snap3["at"], starts[2]["at"]);
    assert_eq!(snap3["mode"], "continue");
    assert_eq!(snap3["budget_dollars"], 25.0);
    assert_eq!(snap3["continue_message"], "Focus on v2.");
    assert_eq!(snap3["judge"]["time_limit_seconds"], 45);
    assert_eq!(read(&part3.join("problem.md")), "Updated problem v2.\n");
    assert_eq!(read(&part3.join("judge.json")), judge_json_v2.to_string());
    assert_eq!(read(&part3.join("agent_prompt.md")), "Updated prompt v2.\n");
    assert_eq!(
        read(&part3.join("operating_principle.md")),
        "Operating principle v2.\n"
    );
    let brief1_v3 = snap3["roles_and_agents"][0]["brief_snapshot"]
        .as_str()
        .expect("brief 1 v3");
    assert_eq!(read(&part3.join(brief1_v3)), "Explorer A v2.\n");

    let mut part3_files = Vec::new();
    collect_files_under(&part3, &mut part3_files);
    for file in &part3_files {
        let body = read(file);
        for needle in forbidden_needles {
            assert!(
                !body.contains(needle),
                "secret or credential path {needle:?} leaked into {}",
                file.display()
            );
        }
    }

    assert_eq!(read(&snap1_path), snap1_text_before);
    assert_eq!(read(&part1.join("problem.md")), PROBLEM);
    assert_eq!(read(&part1.join("judge.json")), judge_json_v1.to_string());
    assert_eq!(read(&part1.join("agent_prompt.md")), PROMPT);
    assert_eq!(
        read(&part1.join("operating_principle.md")),
        "Operating principle v1.\n"
    );
    assert_eq!(read(&part1.join(brief1_rel)), "Explorer A v1.\n");

    let events_before_collision = swarm.events().len();
    std::fs::create_dir_all(swarm.run.join("parts/4")).expect("pre-create parts/4");
    let collision_err = swarm.refuses("continue", &[]);
    assert!(collision_err.contains("parts/4"), "{collision_err}");
    let drain_collision_err = swarm.refuses("drain", &[]);
    assert!(
        drain_collision_err.contains("parts/4"),
        "{drain_collision_err}"
    );
    assert_eq!(swarm.events().len(), events_before_collision);
    std::fs::remove_dir(swarm.run.join("parts/4")).expect("remove dir");

    let symlink_target = swarm.root.join("outside-target");
    std::fs::create_dir_all(&symlink_target).expect("create target");
    std::os::unix::fs::symlink(&symlink_target, swarm.run.join("parts/4"))
        .expect("symlink parts/4");
    let symlink_err = swarm.refuses("continue", &[]);
    assert!(symlink_err.contains("symlink"), "{symlink_err}");
    assert_eq!(swarm.events().len(), events_before_collision);
    assert!(
        std::fs::read_dir(&symlink_target)
            .expect("read target")
            .next()
            .is_none()
    );

    let bad_fresh = Swarm::new(&["exit 1"]);
    let fresh_target = bad_fresh.root.join("fresh-target");
    std::fs::create_dir_all(&fresh_target).expect("create fresh target");
    std::os::unix::fs::symlink(&fresh_target, bad_fresh.run.join("parts")).expect("symlink parts");
    let fresh_err = bad_fresh.refused();
    assert!(fresh_err.contains("symlink"), "{fresh_err}");
    assert!(!bad_fresh.run.join("journal.jsonl").exists());
}

#[test]
fn per_epoch_pricing_and_model_attribution_across_continue_and_replace() {
    let continue_swarm = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
  printf '{"event":"model","input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
  exit 1
  ;;
2)
  printf '{"event":"model","input_tokens":500000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
  idle
  ;;
esac"#])
    .with("model", json!("model-v1"))
    .with("budget_dollars", json!(10.0))
    .with(
        "prices",
        json!({"input": 1.0, "cached_input": 0.5, "output": 2.0}),
    );

    continue_swarm.ended("agents_ended");
    assert_eq!(continue_swarm.end()["spend_dollars"], 1.0);
    assert_eq!(
        continue_swarm.events_named("start")[0]["agent_epochs"],
        json!([{
            "agent": 1,
            "model": "model-v1",
            "prices": {"input": 1.0, "cached_input": 0.5, "output": 2.0},
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        }])
    );

    let continue_swarm = continue_swarm
        .with("model", json!("model-v2"))
        .with("budget_dollars", json!(6.0))
        .with(
            "prices",
            json!({"input": 10.0, "cached_input": 5.0, "output": 20.0}),
        );
    continue_swarm.config_write();
    let status_before_part2 = continue_swarm.status();
    assert!(
        status_before_part2.contains("\nspend\t$1.00 / $10.00\n"),
        "editing config.json before continue must not reprice Part 1: {status_before_part2}"
    );

    continue_swarm.continued("budget");
    assert_eq!(continue_swarm.last_end()["spend_dollars"], 6.0);
    assert_eq!(
        continue_swarm.events_named("start")[1]["agent_epochs"],
        json!([{
            "agent": 1,
            "model": "model-v2",
            "prices": {"input": 10.0, "cached_input": 5.0, "output": 20.0},
            "input_tokens": 1000000,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        }])
    );
    let status_after_part2 = continue_swarm.status();
    assert!(
        status_after_part2.contains("\nspend\t$6.00 / $6.00\n"),
        "{status_after_part2}"
    );
    assert!(
        status_after_part2.contains("\n1\t-\tstopped\t2\t$6.00\t"),
        "{status_after_part2}"
    );

    let replace_swarm = Swarm::new(&[r#"
echo start >> starts
if [ ! -e "$ROOT/part2" ]; then
  printf '{"event":"model","input_tokens":1000000,"cached_input_tokens":500000,"output_tokens":250000}\n' >> "$session/journal.jsonl"
  exit 1
elif [ ! -e "$ROOT/part3" ]; then
  printf '{"event":"model","input_tokens":250000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
  exit 1
else
  printf '{"event":"model","input_tokens":100000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
  exit 1
fi"#])
    .with("model", json!("model-a"))
    .with("budget_dollars", json!(20.0))
    .with(
        "prices",
        json!({"input": 2.0, "cached_input": 1.0, "output": 4.0}),
    );

    replace_swarm.ended("agents_ended");
    assert_eq!(replace_swarm.end()["spend_dollars"], 2.5);

    let replace_swarm = replace_swarm
        .with("model", json!("model-b"))
        .with("budget_dollars", json!(20.0))
        .with(
            "prices",
            json!({"input": 20.0, "cached_input": 10.0, "output": 40.0}),
        );
    replace_swarm.config_write();
    replace_swarm.replace(1);

    let replaced_events = replace_swarm.events_named("agent_replaced");
    assert_eq!(replaced_events.len(), 1);
    assert_eq!(replaced_events[0]["agent"], 1);
    assert!(replaced_events[0].get("session").is_none());
    assert!(!replace_swarm.run.join("replaced").exists());
    assert_eq!(replaced_events[0]["model"], "model-a");
    assert_eq!(
        replaced_events[0]["prices"],
        json!({"input": 2.0, "cached_input": 1.0, "output": 4.0})
    );
    assert_eq!(replaced_events[0]["input_tokens"], 1000000);
    assert_eq!(replaced_events[0]["cached_input_tokens"], 500000);
    assert_eq!(replaced_events[0]["output_tokens"], 250000);
    assert_eq!(replaced_events[0]["dollars"], 2.5);

    let status_after_replace = replace_swarm.status();
    assert!(
        status_after_replace.contains("\nspend\t$2.50 / $20.00\n"),
        "replaced session must freeze at Model A prices: {status_after_replace}"
    );

    std::fs::write(replace_swarm.root.join("part2"), "").expect("mark part2");
    replace_swarm.continued("agents_ended");
    assert_eq!(replace_swarm.last_end()["spend_dollars"], 7.5);
    let status_part2 = replace_swarm.status();
    assert!(
        status_part2.contains("\nspend\t$7.50 / $20.00\n"),
        "{status_part2}"
    );
    assert!(
        status_part2.contains("\n1\t-\tended: exit 1 after 0 restarts\t2\t$7.50\t"),
        "{status_part2}"
    );

    std::fs::write(replace_swarm.root.join("part3"), "").expect("mark part3");
    let replace_swarm = replace_swarm.with(
        "prices",
        json!({"input": 50.0, "cached_input": 25.0, "output": 100.0}),
    );
    replace_swarm.continued("agents_ended");
    assert_eq!(replace_swarm.last_end()["spend_dollars"], 12.5);

    let replace_swarm = replace_swarm.with("model", json!("model-c")).with(
        "prices",
        json!({"input": 100.0, "cached_input": 50.0, "output": 200.0}),
    );
    replace_swarm.config_write();
    replace_swarm.replace(1);
    let replaced_events = replace_swarm.events_named("agent_replaced");
    assert_eq!(replaced_events.len(), 2);
    assert!(replaced_events[1].get("session").is_none());
    assert!(!replace_swarm.run.join("replaced").exists());
    assert_eq!(replaced_events[1]["model"], "model-b");
    assert_eq!(
        replaced_events[1]["prices"],
        json!({"input": 50.0, "cached_input": 25.0, "output": 100.0})
    );
    assert_eq!(replaced_events[1]["input_tokens"], 350000);
    assert_eq!(replaced_events[1]["dollars"], 10.0);

    let status_after_second_replace = replace_swarm.status();
    assert!(
        status_after_second_replace.contains("\nspend\t$12.50 / $20.00\n"),
        "{status_after_second_replace}"
    );
}

#[test]
fn optional_judge_spend_dollars_reporting_recheck_and_strict_validation() {
    let swarm = Swarm::new(&[r#"
printf '{"event":"model","input_tokens":500000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
printf '{"valid":true,"dedup_key":"bug/one","notes":"valid one","spend_dollars":0.25}\n' > answer
submit answer > /dev/null
printf '{"valid":false,"notes":"sci fail","spend_dollars":0.15}\n' > answer
submit answer > /dev/null
printf '{"valid":false,"failure_reason":"judge_refusal","notes":"refused","spend_dollars":0.05}\n' > answer
submit answer > /dev/null
printf '{"valid":false,"failure_reason":"invalid_submission","notes":"bad fmt","spend_dollars":0.04}\n' > answer
submit answer > /dev/null
printf '{"valid":true,"dedup_key":"bug/one","notes":"dup","spend_dollars":0.20}\n' > answer
submit answer > /dev/null
printf '{"valid":true,"dedup_key":"bug/bad-w","notes":"bad w","withdraws":[999],"spend_dollars":0.11}\n' > answer
submit answer > /dev/null
printf '{"valid":true,"dedup_key":"bug/free","notes":"no spend"}\n' > answer
submit answer > /dev/null
await judged 7
exit 1"#])
    .judge_collection()
    .starting_record(r#"{"valid":true,"dedup_key":"bug/seed","notes":"seed","spend_dollars":0.10}"#)
    .with("max_pending_per_agent", json!(7))
    .with("budget_dollars", json!(1.0));

    swarm.ended("agents_ended");
    assert_eq!(swarm.end()["spend_dollars"], 0.5);

    for (author, number) in [
        ("package", 0),
        ("1", 1),
        ("1", 2),
        ("1", 3),
        ("1", 4),
        ("1", 5),
        ("1", 6),
        ("1", 7),
    ] {
        let on_disk = swarm.result(author, number);
        assert!(
            on_disk.get("spend_dollars").is_none() && on_disk.get("judge_spend_dollars").is_none(),
            "result file {author}/{number}.json must keep existing schema: {on_disk}"
        );
    }

    let result_events = swarm.events_named("result");
    assert_eq!(result_events.len(), 8);
    let expected_spends = [
        (0, Some(0.10)),
        (1, Some(0.25)),
        (2, Some(0.15)),
        (3, Some(0.05)),
        (4, Some(0.04)),
        (5, Some(0.20)),
        (6, Some(0.11)),
        (7, None),
    ];
    for (number, expected) in expected_spends {
        let ev = result_events
            .iter()
            .find(|event| event["number"] == number)
            .expect("result event");
        match expected {
            Some(dollars) => {
                let actual = ev["judge_spend_dollars"]
                    .as_f64()
                    .unwrap_or_else(|| panic!("missing judge_spend_dollars on R-{number}: {ev}"));
                assert!(
                    (actual - dollars).abs() < 1e-9,
                    "R-{number}: expected {dollars}, got {actual}"
                );
            }
            None => {
                assert!(
                    ev.get("judge_spend_dollars").is_none(),
                    "R-{number} must omit judge_spend_dollars: {ev}"
                );
            }
        }
    }

    let status = swarm.status();
    assert!(
        status.contains("\nspend\t$0.50 / $1.00\njudge_spend\t$0.90\n"),
        "judge_spend must print immediately after spend and separately from worker spend: {status}"
    );

    let recheck_cmd = r#"python3 - <<'PY'
import json, os, sys
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
assert "spend_dollars" not in j, f"SMENOS_JUDGMENT must omit spend_dollars: {j}"
mode = open("answer").read().strip().split()[0]
if mode == "identity":
    print(json.dumps(j))
elif mode == "additive":
    j["spend_dollars"] = 0.15
    print(json.dumps(j))
elif mode == "fail-recheck":
    sys.stderr.write("recheck boom\n")
    sys.exit(7)
else:
    print(json.dumps(j))
PY"#;

    let recheck_judge_cmd = r#"set -f; set -- $(cat answer)
mode=$1; gate=$2; measure=$3
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":$measure,\"notes\":\"$mode\",\"spend_dollars\":0.30}""#;

    let recheck_swarm = Swarm::new(&[r#"
echo 'first g1 10' > answer; submit answer > /dev/null
echo 'identity g2 8' > answer; submit answer > /dev/null
echo 'additive g3 7' > answer; submit answer > /dev/null
echo 'fail-recheck g4 6' > answer; submit answer > /dev/null
await judged 4
exit 1"#])
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(4))
    .judge_json(json!({
        "command": recheck_judge_cmd,
        "recheck": {
            "command": recheck_cmd,
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));

    let recheck_child = recheck_swarm.spawn();
    wait_for("subs 1 and 2 judging in parallel", || {
        recheck_swarm.package.join("started-g1").exists()
            && recheck_swarm.package.join("started-g2").exists()
    });
    std::fs::write(recheck_swarm.package.join("open-g1"), "").expect("open g1");
    wait_for("sub 1 settled and sub 3 judging", || {
        recheck_swarm.run.join("results/1/1.json").exists()
            && recheck_swarm.package.join("started-g3").exists()
    });
    std::fs::write(recheck_swarm.package.join("open-g2"), "").expect("open g2");
    wait_for("sub 2 settled and sub 4 judging", || {
        recheck_swarm.run.join("results/1/2.json").exists()
            && recheck_swarm.package.join("started-g4").exists()
    });
    std::fs::write(recheck_swarm.package.join("open-g3"), "").expect("open g3");
    wait_for("sub 3 settled", || {
        recheck_swarm.run.join("results/1/3.json").exists()
    });
    std::fs::write(recheck_swarm.package.join("open-g4"), "").expect("open g4");
    let recheck_out = finished(recheck_child);
    assert!(
        recheck_out.status.success(),
        "{}",
        String::from_utf8_lossy(&recheck_out.stderr)
    );
    let rechecked_numbers: Vec<u64> = recheck_swarm
        .events_named("recheck")
        .iter()
        .map(|e| e["number"].as_u64().expect("recheck number"))
        .collect();
    assert_eq!(rechecked_numbers, vec![2, 3, 4]);

    let recheck_results = recheck_swarm.events_named("result");
    let spend_of = |number: u64| -> f64 {
        recheck_results
            .iter()
            .find(|e| e["number"] == number)
            .expect("result event")["judge_spend_dollars"]
            .as_f64()
            .unwrap_or_else(|| panic!("missing judge_spend_dollars on R-{number}"))
    };
    assert!((spend_of(1) - 0.30).abs() < 1e-9);
    assert!(
        (spend_of(2) - 0.30).abs() < 1e-9,
        "identity recheck must not double-count command spend: {}",
        spend_of(2)
    );
    assert!(
        (spend_of(3) - 0.45).abs() < 1e-9,
        "additive recheck must sum command and recheck spend: {}",
        spend_of(3)
    );
    assert_eq!(
        recheck_swarm.result("1", 4)["failure_reason"],
        "judge_error"
    );
    assert!(
        (spend_of(4) - 0.30).abs() < 1e-9,
        "failed recheck must preserve command spend: {}",
        spend_of(4)
    );
    let recheck_status = recheck_swarm.status();
    assert!(
        recheck_status.contains("\nspend\t$0.00 / $10.00\njudge_spend\t$1.35\n"),
        "{recheck_status}"
    );

    let invalid_spend_swarm = Swarm::new(&[r#"
printf '{"valid":true,"measure":10,"notes":"seed"}\n' > answer
submit answer > /dev/null
printf '{"valid":true,"measure":5,"notes":"neg","withdraws":[1],"spend_dollars":-0.01}\n' > answer
submit answer > /dev/null
printf '{"valid":true,"measure":5,"notes":"str","withdraws":[1],"spend_dollars":"0.5"}\n' > answer
submit answer > /dev/null
printf '{"valid":true,"measure":5,"notes":"null","withdraws":[1],"spend_dollars":null}\n' > answer
submit answer > /dev/null
printf '{"valid":true,"measure":5,"notes":"bool","withdraws":[1],"spend_dollars":true}\n' > answer
submit answer > /dev/null
printf '{"valid":true,"measure":5,"notes":"inf","withdraws":[1],"spend_dollars":1e400}\n' > answer
submit answer > /dev/null
await judged 6
exit 1"#])
    .with("max_pending_per_agent", json!(6))
    .judge_json(json!({
        "command": "cat answer",
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));

    invalid_spend_swarm.ended("agents_ended");
    assert_eq!(invalid_spend_swarm.result("1", 1)["verdict"], "valid");
    for number in 2..=6 {
        let res = invalid_spend_swarm.result("1", number);
        assert_eq!(res["verdict"], "invalid", "R-{number}: {res}");
        assert_eq!(res["failure_reason"], "judge_error", "R-{number}: {res}");
        let ev = invalid_spend_swarm
            .events_named("result")
            .into_iter()
            .find(|e| e["number"] == number)
            .expect("result event");
        assert!(
            ev.get("judge_spend_dollars").is_none(),
            "R-{number} must not record invalid spend: {ev}"
        );
    }
    let invalid_status = invalid_spend_swarm.status();
    assert!(
        !invalid_status.contains("judge_spend"),
        "status must omit judge_spend when no judge reported valid spend: {invalid_status}"
    );
}

#[test]
fn part_snapshots_epoch_spend_adversarial_hardening() {
    let wrap_budget = Swarm::new(&[r#"
printf '{"event":"model","input_tokens":18446744073709551615,"cached_input_tokens":0,"output_tokens":0}\n{"event":"model","input_tokens":1,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
idle"#])
    .with("sandbox", json!("bwrap"))
    .with("budget_dollars", json!(10.0));
    wrap_budget.ended("budget");
    let wrap_rejected = wrap_budget.events_named("agent_journal_rejected");
    assert!(
        wrap_rejected.iter().any(|event| {
            event["error"]
                .as_str()
                .is_some_and(|message| message.contains("overflow"))
        }),
        "expected overflow rejection event: {wrap_rejected:?}"
    );

    let wrap_cached = Swarm::new(&[r#"
printf '{"event":"model","input_tokens":18446744073709551615,"cached_input_tokens":100,"output_tokens":0}\n{"event":"model","input_tokens":1,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
exit 1"#])
    .with("sandbox", json!("bwrap"))
    .with(
        "prices",
        json!({"input": 0.0, "cached_input": 0.0, "output": 0.0}),
    );
    wrap_cached.ended("agents_ended");
    assert!(
        wrap_cached
            .events_named("agent_journal_rejected")
            .iter()
            .any(|event| {
                event["error"]
                    .as_str()
                    .is_some_and(|message| message.contains("overflow"))
            }),
        "{:?}",
        wrap_cached.events_named("agent_journal_rejected")
    );
    assert!(wrap_cached.status().contains("\nspend\t$0.00 / $10.00\n"));

    let huge_price = Swarm::new(&[r#"
printf '{"event":"model","input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
idle"#])
    .with(
        "prices",
        json!({"input": 1e308, "cached_input": 0.0, "output": 0.0}),
    );
    let huge_out = huge_price.finish();
    assert_eq!(
        huge_out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&huge_out.stderr)
    );
    let huge_stderr = String::from_utf8_lossy(&huge_out.stderr);
    assert!(
        huge_stderr.starts_with("smenos: ") && !huge_stderr.contains("panicked"),
        "{huge_stderr}"
    );
    let huge_status = huge_price.command("status").output().expect("run status");
    assert_eq!(huge_status.status.code(), Some(1));
    assert!(
        !String::from_utf8_lossy(&huge_status.stdout).contains("inf"),
        "{}",
        String::from_utf8_lossy(&huge_status.stdout)
    );
    let huge_status_err = String::from_utf8_lossy(&huge_status.stderr);
    assert!(
        huge_status_err.starts_with("smenos: ") && !huge_status_err.contains("panicked"),
        "{huge_status_err}"
    );

    let dual_overflow = Swarm::new(&["exit 1", "exit 1"]);
    dual_overflow.ended("agents_ended");
    let mut journal_text = read(&dual_overflow.run.join("journal.jsonl"));
    journal_text.push_str(&format!(
        "{}\n{}\n",
        json!({"event": "agent_replaced", "at": 2000, "agent": 1, "dollars": 1e308}),
        json!({"event": "agent_replaced", "at": 2001, "agent": 2, "dollars": 1e308}),
    ));
    std::fs::write(dual_overflow.run.join("journal.jsonl"), journal_text)
        .expect("append huge replaced events");
    for subcommand in ["status", "continue", "drain"] {
        let out = dual_overflow
            .command(subcommand)
            .stdin(Stdio::null())
            .output()
            .expect("run subcommand");
        assert_eq!(
            out.status.code(),
            Some(1),
            "{subcommand}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("inf"),
            "{subcommand}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.starts_with("smenos: ") && !err.contains("panicked"),
            "{subcommand}: {err}"
        );
    }

    let prompt_drain_swarm = Swarm::new(&["exit 1"]);
    prompt_drain_swarm.ended("agents_ended");
    let secret_prompt = prompt_drain_swarm.root.join("secret-prompt.txt");
    std::fs::write(&secret_prompt, "PROMPT-SYMLINK-SECRET\n").expect("write secret prompt");
    let prompt_path = prompt_drain_swarm.root.join("prompt.md");
    std::fs::remove_file(&prompt_path).expect("remove original prompt");
    std::os::unix::fs::symlink(&secret_prompt, &prompt_path).expect("symlink prompt");
    let drain_symlink_out = prompt_drain_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("drain with symlink prompt");
    assert!(
        drain_symlink_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_symlink_out.stderr)
    );
    assert!(
        !prompt_drain_swarm
            .run
            .join("parts/2/agent_prompt.md")
            .exists()
    );

    std::fs::remove_file(&prompt_path).expect("remove prompt symlink");
    std::fs::write(&prompt_path, "unreadable prompt\n").expect("write prompt");
    std::fs::set_permissions(&prompt_path, std::fs::Permissions::from_mode(0o000))
        .expect("chmod 000 prompt");
    let drain_unreadable_out = prompt_drain_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("drain with unreadable prompt");
    std::fs::set_permissions(&prompt_path, std::fs::Permissions::from_mode(0o600))
        .expect("restore prompt perms");
    assert!(
        drain_unreadable_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_unreadable_out.stderr)
    );
    assert!(
        !prompt_drain_swarm
            .run
            .join("parts/3/agent_prompt.md")
            .exists()
    );

    let replace_zero = Swarm::new(&["exit 1"]);
    replace_zero.ended("agents_ended");
    std::fs::create_dir_all(replace_zero.run.join("agents/0")).expect("create agents/0");
    let replace_zero_out = replace_zero
        .command("replace")
        .arg("0")
        .output()
        .expect("run replace 0");
    assert_eq!(replace_zero_out.status.code(), Some(1));
    let replace_zero_err = String::from_utf8_lossy(&replace_zero_out.stderr);
    assert!(
        replace_zero_err.contains("\"0\" is not an agent's number")
            && !replace_zero_err.contains("panicked"),
        "{replace_zero_err}"
    );
    assert!(replace_zero.run.join("agents/0").is_dir());
}

#[test]
fn usage_limit_single_provider_ends_run_immediately() {
    let swarm = Swarm::new(&[
        r#"await test -e $ROOT/two-started; echo "provider A exhausted" >&2; exit 3"#,
        r#"touch $ROOT/two-started; idle"#,
    ]);
    let brief = swarm.brief("brief.md", b"Work on the problem.\n");
    let auth_a_dir = swarm.root.join("auth-single-a");
    std::fs::create_dir_all(&auth_a_dir).expect("create auth-single-a");
    let auth_a = auth_a_dir.join("secret-single-cred.json");
    std::fs::write(&auth_a, "{}").expect("write auth-a");
    let swarm = swarm
        .with("restarts_max", json!(2))
        .with("auth_file", json!(&auth_a))
        .with(
            "roles",
            json!([
                { "name": "worker", "count": 2, "brief": brief },
            ]),
        );
    swarm.ended("usage_limit");
    assert!(
        swarm.events_named("agent_quiesced").is_empty(),
        "{:?}",
        swarm.events_named("agent_quiesced")
    );
    let end = swarm.end();
    assert_eq!(end["agent"], 1);
    assert_eq!(end["output_last_line"], "provider A exhausted");
    let status = swarm.status();
    assert!(
        status.starts_with("run\tended: usage_limit\t\"provider A exhausted\"\n"),
        "{status}"
    );
    assert!(!status.contains("\nquiesced\t"), "{status}");
    assert!(
        status.ends_with(
            "1\tworker\tended: usage limit\t1\t$0.00\t0\t0\t-\t-\t\"provider A exhausted\"\n\
             2\tworker\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{status}"
    );
    let journal = read(&swarm.run.join("journal.jsonl"));
    for secret in ["auth-single-a", "secret-single-cred.json"] {
        assert!(
            !journal.contains(secret),
            "journal leaked {secret}: {journal}"
        );
        assert!(!status.contains(secret), "status leaked {secret}: {status}");
    }
}

#[test]
fn usage_limit_quiesces_same_credential_cohort_keeps_other_provider_and_continues() {
    let swarm = Swarm::new(&[
        r#"
if grep -q "auth-a-fresh" "$session/config.json"; then
    printf '3\n' > answer
    n=$(submit answer) || exit 2
    until results | grep -q "^$n	"; do sleep 0.02; done
    exit 0
fi
touch "$ROOT/a1-ready"
await test -e "$ROOT/all-ready"
echo "provider A quota exceeded" >&2
exit 3"#,
        r#"
if grep -q "auth-a-fresh" "$session/config.json"; then
    exit 0
fi
echo $$ > "$ROOT/a2-pid"
touch "$ROOT/a2-ready"
idle"#,
        r#"
if grep -q "auth-a-fresh" "$session/config.json"; then
    exit 0
fi
touch "$ROOT/a3-ready"
exit 1"#,
        r#"
if test -e "$ROOT/part2"; then
    exit 0
fi
touch "$ROOT/b4-ready"
await test -e "$ROOT/release-4"
printf '7\n' > answer
n=$(submit answer) || exit 2
until results | grep -q "^$n	"; do sleep 0.02; done
exit 0"#,
    ]);
    let brief_a = swarm.brief("brief-a.md", b"Provider A worker.\n");
    let brief_b = swarm.brief("brief-b.md", b"Provider B worker.\n");
    let auth_a_dir = swarm.root.join("auth-a-dir");
    let auth_b_dir = swarm.root.join("auth-b-dir");
    let auth_a_fresh_dir = swarm.root.join("auth-a-fresh-dir");
    std::fs::create_dir_all(&auth_a_dir).expect("create auth-a-dir");
    std::fs::create_dir_all(&auth_b_dir).expect("create auth-b-dir");
    std::fs::create_dir_all(&auth_a_fresh_dir).expect("create auth-a-fresh-dir");
    let auth_a = auth_a_dir.join("cred-a.json");
    let auth_a_alias = auth_a_dir.join("cred-a-alias.json");
    let auth_b = auth_b_dir.join("cred-b.json");
    let auth_a_fresh = auth_a_fresh_dir.join("cred-a-fresh.json");
    std::fs::write(&auth_a, "{}").expect("write auth-a");
    std::os::unix::fs::symlink(&auth_a, &auth_a_alias).expect("symlink auth-a-alias");
    std::fs::write(&auth_b, "{}").expect("write auth-b");
    std::fs::write(&auth_a_fresh, "{}").expect("write auth-a-fresh");

    let swarm = swarm
        .with("restarts_max", json!(2))
        .with("continue_minutes_min", json!(2.0))
        .with("continue_wait_seconds", json!(30))
        .with("auth_file", json!(&auth_a))
        .with(
            "roles",
            json!([
                { "name": "prov-a", "count": 2, "brief": brief_a },
                { "name": "prov-a-alias", "count": 1, "brief": brief_a, "auth_file": &auth_a_alias },
                {
                    "name": "prov-b",
                    "count": 1,
                    "brief": brief_b,
                    "provider": "anthropic",
                    "model": "claude-under-test",
                    "api_base": "http://anthropic.invalid",
                    "auth_file": &auth_b,
                    "max_output_tokens": 1024,
                },
            ]),
        );

    let child = swarm.spawn();
    wait_for("all agents ready and agent 3 waiting restart", || {
        swarm.root.join("a1-ready").exists()
            && swarm.root.join("a2-ready").exists()
            && swarm.root.join("a3-ready").exists()
            && swarm.root.join("b4-ready").exists()
            && swarm
                .events_named("agent_exit")
                .iter()
                .any(|event| event["agent"] == 3 && event["then"] == "restart")
    });
    std::fs::write(swarm.root.join("all-ready"), "").expect("release trigger");

    wait_for("credential A cohort quiesced", || {
        swarm.events_named("agent_quiesced").len() == 3
    });

    let quiesced = swarm.events_named("agent_quiesced");
    let mut quiesced_agents: Vec<u64> = quiesced
        .iter()
        .map(|event| event["agent"].as_u64().expect("agent number"))
        .collect();
    quiesced_agents.sort_unstable();
    assert_eq!(quiesced_agents, vec![1, 2, 3], "{quiesced:?}");
    for event in &quiesced {
        assert_eq!(event["reason"], "usage_limit", "{event}");
        assert_eq!(event["triggered_by"], 1, "{event}");
    }

    let a2_pid = read(&swarm.root.join("a2-pid")).trim().to_owned();
    let kill_check = Command::new("kill")
        .args(["-0", &a2_pid])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("probe agent 2 pid");
    assert!(
        !kill_check.success(),
        "quiesced sibling agent 2 pid {a2_pid} is still alive"
    );

    assert!(
        swarm
            .events_named("agent_exit")
            .iter()
            .all(|event| event["agent"] != 2),
        "quiesced sibling must not emit agent_exit: {:?}",
        swarm.events_named("agent_exit")
    );
    assert_eq!(
        swarm
            .events_named("agent_start")
            .iter()
            .filter(|event| event["agent"] == 3)
            .count(),
        1,
        "quiesced waiting-restart sibling must not restart"
    );

    let live_status = swarm.status();
    assert!(live_status.starts_with("run\trunning\n"), "{live_status}");
    assert!(
        live_status.contains("\nquiesced\t3 (usage_limit: agents 1, 2, 3)\n"),
        "{live_status}"
    );
    assert!(
        live_status.contains(
            "1\tprov-a\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t\"provider A quota exceeded\"\n\
             2\tprov-a\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t-\n\
             3\tprov-a-alias\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{live_status}"
    );
    assert!(
        live_status.contains("\n4\tprov-b\trunning\t1\t"),
        "{live_status}"
    );

    std::fs::write(swarm.root.join("release-4"), "").expect("release agent 4");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: agents_finished\n"
    );
    assert_eq!(swarm.end()["reason"], "agents_finished");
    assert_eq!(swarm.result("4", 1)["verdict"], "valid");
    assert_eq!(swarm.result("4", 1)["measure"], 7.0);

    let final_status = swarm.status();
    assert!(
        final_status.starts_with("run\tended: agents_finished\n"),
        "{final_status}"
    );
    assert!(
        final_status.contains("\nquiesced\t3 (usage_limit: agents 1, 2, 3)\n"),
        "{final_status}"
    );
    assert!(
        final_status.ends_with(
            "1\tprov-a\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t\"provider A quota exceeded\"\n\
             2\tprov-a\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t-\n\
             3\tprov-a-alias\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t-\n\
             4\tprov-b\tfinished\t1\t$0.00\t1\t1\t7\t-\t-\n"
        ),
        "{final_status}"
    );

    let journal = read(&swarm.run.join("journal.jsonl"));
    for secret in [
        "auth-a-dir",
        "auth-b-dir",
        "cred-a.json",
        "cred-a-alias.json",
        "cred-b.json",
    ] {
        assert!(
            !journal.contains(secret),
            "journal leaked {secret}: {journal}"
        );
        assert!(
            !live_status.contains(secret),
            "live status leaked {secret}: {live_status}"
        );
        assert!(
            !final_status.contains(secret),
            "final status leaked {secret}: {final_status}"
        );
    }

    std::fs::write(swarm.root.join("part2"), "").expect("mark part2");
    let swarm = swarm.with("auth_file", json!(&auth_a_fresh)).with(
        "roles",
        json!([
            { "name": "prov-a", "count": 2, "brief": brief_a },
            { "name": "prov-a-alias", "count": 1, "brief": brief_a, "auth_file": &auth_a_fresh },
            {
                "name": "prov-b",
                "count": 1,
                "brief": brief_b,
                "provider": "anthropic",
                "model": "claude-under-test",
                "api_base": "http://anthropic.invalid",
                "auth_file": &auth_b,
                "max_output_tokens": 1024,
            },
        ]),
    );
    swarm.continued("agents_finished");
    assert_eq!(swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["measure"], 3.0);
    let continued_status = swarm.status();
    assert!(
        continued_status.starts_with("run\tended: agents_finished\n"),
        "{continued_status}"
    );
    assert!(
        !continued_status.contains("\nquiesced\t"),
        "part 2 must clear prior part's quiesced summary: {continued_status}"
    );
    assert!(
        continued_status.ends_with(
            "1\tprov-a\tfinished\t2\t$0.00\t1\t1\t3\t-\t-\n\
             2\tprov-a\tfinished\t2\t$0.00\t0\t0\t-\t-\t-\n\
             3\tprov-a-alias\tfinished\t2\t$0.00\t0\t0\t-\t-\t-\n\
             4\tprov-b\tfinished\t2\t$0.00\t1\t1\t7\t-\t-\n"
        ),
        "{continued_status}"
    );
}

#[test]
fn usage_limit_second_provider_exhausted_ends_run_cleanly() {
    let swarm = Swarm::new(&[
        r#"
await test -e "$ROOT/ready-all"
echo "quota A exhausted" >&2
exit 3"#,
        r#"
touch "$ROOT/a2-done-turn"
exit 0"#,
        r#"
touch "$ROOT/b3-ready"
await test -e "$ROOT/release-3"
echo "quota B exhausted" >&2
exit 3"#,
    ]);
    let brief = swarm.brief("brief.md", b"Work.\n");
    let auth_a_dir = swarm.root.join("auth-second-a");
    let auth_b_dir = swarm.root.join("auth-second-b");
    std::fs::create_dir_all(&auth_a_dir).expect("create auth-second-a");
    std::fs::create_dir_all(&auth_b_dir).expect("create auth-second-b");
    let auth_a = auth_a_dir.join("a.json");
    let auth_b = auth_b_dir.join("b.json");
    std::fs::write(&auth_a, "{}").expect("write a.json");
    std::fs::write(&auth_b, "{}").expect("write b.json");

    let swarm = swarm
        .with("continue_minutes_min", json!(0.0))
        .with("continue_wait_seconds", json!(30))
        .with("auth_file", json!(&auth_a))
        .with(
            "roles",
            json!([
                { "name": "acct-a", "count": 2, "brief": brief },
                { "name": "acct-b", "count": 1, "brief": brief, "auth_file": &auth_b },
            ]),
        );

    let child = swarm.spawn();
    wait_for("agent 2 waiting continue and agent 3 running", || {
        swarm.root.join("a2-done-turn").exists()
            && swarm.root.join("b3-ready").exists()
            && swarm
                .events_named("agent_exit")
                .iter()
                .any(|event| event["agent"] == 2 && event["then"] == "continue")
    });
    std::fs::write(swarm.root.join("ready-all"), "").expect("trigger provider A limit");

    wait_for("provider A agents quiesced", || {
        swarm.events_named("agent_quiesced").len() == 2
    });
    let live_status = swarm.status();
    assert!(live_status.starts_with("run\trunning\n"), "{live_status}");
    assert!(
        live_status.contains("\nquiesced\t2 (usage_limit: agents 1, 2)\n"),
        "{live_status}"
    );
    assert!(
        live_status.contains("\n3\tacct-b\trunning\t1\t"),
        "{live_status}"
    );

    std::fs::write(swarm.root.join("release-3"), "").expect("trigger provider B limit");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: usage_limit\n"
    );
    let end = swarm.end();
    assert_eq!(end["reason"], "usage_limit");
    assert_eq!(end["agent"], 3);
    assert_eq!(end["output_last_line"], "quota B exhausted");
    let final_status = swarm.status();
    assert!(
        final_status.starts_with("run\tended: usage_limit\t\"quota B exhausted\"\n"),
        "{final_status}"
    );
    assert!(
        final_status.contains("\nquiesced\t2 (usage_limit: agents 1, 2)\n"),
        "{final_status}"
    );
    assert!(
        final_status.ends_with(
            "1\tacct-a\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t\"quota A exhausted\"\n\
             2\tacct-a\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t-\n\
             3\tacct-b\tended: usage limit\t1\t$0.00\t0\t0\t-\t-\t\"quota B exhausted\"\n"
        ),
        "{final_status}"
    );
    let journal = read(&swarm.run.join("journal.jsonl"));
    for secret in ["auth-second-a", "auth-second-b"] {
        assert!(
            !journal.contains(secret),
            "journal leaked {secret}: {journal}"
        );
        assert!(
            !final_status.contains(secret),
            "status leaked {secret}: {final_status}"
        );
    }
}

#[test]
fn usage_limit_multi_credential_bwrap_and_malformed_quiesced_event_rejected() {
    let swarm = Swarm::new(&[
        r#"
touch ready
until [ -e all-started ]; do sleep 0.02; done
echo "native pool exhausted" >&2
exit 3"#,
        r#"
touch ready
idle"#,
        r#"
touch ready
until [ -e release-3 ]; do sleep 0.02; done
printf '9\n' > answer
n=$(submit answer) || exit 2
until results | grep -q "^$n	"; do sleep 0.02; done
exit 0"#,
    ]);
    let brief_native = swarm.brief("brief-native.md", b"Native worker.\n");
    let brief_solo = swarm.brief("brief-solo.md", b"Solo worker.\n");
    let auth_dir = swarm.root.join("mixed-secret-auth-dir");
    let solo_auth_dir = swarm.root.join("mixed-secret-solo-auth-dir");
    std::fs::create_dir_all(&auth_dir).expect("create auth_dir");
    std::fs::create_dir_all(&solo_auth_dir).expect("create solo_auth_dir");
    let auth_file = auth_dir.join("mixed-cred.json");
    let solo_auth_file = solo_auth_dir.join("solo-cred.json");
    std::fs::write(&auth_file, "{}").expect("write auth_file");
    std::fs::write(&solo_auth_file, "{}").expect("write solo_auth_file");

    let swarm = swarm
        .with("agents", json!(3))
        .with("sandbox", json!("bwrap"))
        .with("continue_minutes_min", json!(999.0))
        .with("auth_file", json!(&auth_file))
        .with(
            "roles",
            json!([
                { "name": "native-pool", "count": 2, "brief": brief_native },
                {
                    "name": "native-solo",
                    "count": 1,
                    "brief": brief_solo,
                    "auth_file": &solo_auth_file,
                },
            ]),
        );

    let child = swarm.spawn();
    wait_for("agents 1, 2 and 3 ready under bwrap", || {
        swarm.work(1, "ready").exists()
            && swarm.work(2, "ready").exists()
            && swarm.work(3, "ready").exists()
    });
    std::fs::write(swarm.work(1, "all-started"), "").expect("trigger native limit");

    wait_for("cohort quiesced while solo 3 runs", || {
        swarm.events_named("agent_quiesced").len() == 2
    });
    let live_status = swarm.status();
    assert!(live_status.starts_with("run\trunning\n"), "{live_status}");
    assert!(
        live_status.contains("\nquiesced\t2 (usage_limit: agents 1, 2)\n"),
        "{live_status}"
    );
    assert!(
        live_status.contains("\n3\tnative-solo\trunning\t1\t"),
        "{live_status}"
    );

    std::fs::write(swarm.work(3, "release-3"), "").expect("release solo 3");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "smenos: the run ended: agents_finished\n"
    );
    assert_eq!(swarm.result("3", 1)["verdict"], "valid");
    assert_eq!(swarm.result("3", 1)["measure"], 9.0);

    let journal = read(&swarm.run.join("journal.jsonl"));
    let final_status = swarm.status();
    for secret in [
        "mixed-secret-auth-dir",
        "mixed-cred.json",
        "mixed-secret-solo-auth-dir",
        "solo-cred.json",
    ] {
        assert!(
            !journal.contains(secret),
            "journal leaked {secret}: {journal}"
        );
        assert!(
            !live_status.contains(secret),
            "live status leaked {secret}: {live_status}"
        );
        assert!(
            !final_status.contains(secret),
            "final status leaked {secret}: {final_status}"
        );
    }

    let original_journal = read(&swarm.run.join("journal.jsonl"));
    for (bad_line, expected_fragment) in [
        (
            json!({"event": "agent_quiesced", "at": 9999, "reason": "usage_limit"}).to_string(),
            "without an agent",
        ),
        (
            json!({"event": "agent_quiesced", "at": 9999, "agent": 0, "reason": "usage_limit"})
                .to_string(),
            "agent 0",
        ),
        (
            json!({"event": "agent_quiesced", "at": 9999, "agent": 1}).to_string(),
            "without a reason",
        ),
    ] {
        std::fs::write(
            swarm.run.join("journal.jsonl"),
            format!("{original_journal}{bad_line}\n"),
        )
        .expect("write malformed journal");
        let bad_out = swarm.command("status").output().expect("run status");
        assert_eq!(bad_out.status.code(), Some(1), "{bad_line}");
        let err = String::from_utf8_lossy(&bad_out.stderr);
        assert!(
            err.contains(expected_fragment) && !err.contains("panicked"),
            "{bad_line}: {err}"
        );
    }
    std::fs::write(swarm.run.join("journal.jsonl"), original_journal).expect("restore journal");
}

#[test]
fn judge_preflight_validation_and_snapshot_recording() {
    for (name, preflight, expected) in [
        (
            "empty-command",
            json!({
                "command": "  \n\t ",
                "time_limit_seconds": 5,
                "memory_bytes": 67108864,
            }),
            "preflight.command",
        ),
        (
            "zero-time",
            json!({
                "command": "exit 0",
                "time_limit_seconds": 0,
                "memory_bytes": 67108864,
            }),
            "preflight",
        ),
        (
            "zero-memory",
            json!({
                "command": "exit 0",
                "time_limit_seconds": 5,
                "memory_bytes": 0,
            }),
            "preflight",
        ),
        (
            "unknown-field",
            json!({
                "command": "exit 0",
                "time_limit_seconds": 5,
                "memory_bytes": 67108864,
                "sandbox": "bwrap",
            }),
            "unknown field",
        ),
        (
            "u64-max-time",
            json!({
                "command": "exit 0",
                "time_limit_seconds": u64::MAX,
                "memory_bytes": 67108864,
            }),
            "too large to time",
        ),
        (
            "i64-max-time",
            json!({
                "command": "exit 0",
                "time_limit_seconds": i64::MAX as u64,
                "memory_bytes": 67108864,
            }),
            "too large to time",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"])
            .starting_record("10\n")
            .judge_json(json!({
                "command": JUDGE,
                "objective": {"kind": "single-direction", "direction": "lower"},
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
                "preflight": preflight,
            }));
        let err = swarm.refused();
        assert!(
            err.contains(expected) && !err.contains("panicked"),
            "{name}: {err}"
        );
    }

    let bad_record = Swarm::new(&["exit 1"])
        .starting_record("bad\n")
        .judge_json(json!({
            "command": r#"touch "$PACKAGE/judge-ran"; echo '{"valid":true,"measure":1,"notes":"ok"}'"#,
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
            "preflight": {
                "command": r#"echo '{"valid":false,"notes":"starting record failed schema"}'; exit 1"#,
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            },
        }));
    let bad_record_err = bad_record.refused();
    assert!(
        bad_record_err.contains("starting record failed schema")
            && bad_record_err.contains("failure_reason: preflight"),
        "{bad_record_err}"
    );
    assert!(
        !bad_record.package.join("judge-ran").exists(),
        "judge.command must never run when starting record fails preflight"
    );

    let ok_swarm = Swarm::new(&[r#"
echo 5 > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .starting_record("10\n")
    .judge_json(json!({
        "command": JUDGE,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
        "preflight": {
            "command": "test -s answer",
            "time_limit_seconds": 7,
            "memory_bytes": 67108864,
        },
    }));
    ok_swarm.ended("agents_ended");
    let snap_judge: Value =
        serde_json::from_str(&read(&ok_swarm.run.join("parts/1/judge.json"))).expect("judge snap");
    assert_eq!(snap_judge["preflight"]["time_limit_seconds"], 7);
    assert_eq!(snap_judge["preflight"]["memory_bytes"], 67108864);
    let snapshot: Value =
        serde_json::from_str(&read(&ok_swarm.run.join("parts/1/snapshot.json"))).expect("snap");
    assert_eq!(snapshot["judge"]["preflight"]["time_limit_seconds"], 7);
    assert_eq!(snapshot["judge"]["preflight"]["memory_bytes"], 67108864);
    assert_judge_dir_empty(&ok_swarm);
}

#[test]
fn judge_preflight_fast_rejects_bad_submissions_while_llm_judge_slot_is_busy() {
    let preflight_cmd = r#"v=$(cat answer)
case "$v" in
  bad-json)
    echo '{"valid":false,"notes":"missing PoC.t.sol"}'
    exit 1
    ;;
  bad-stderr)
    echo "syntax error in report" >&2
    exit 2
    ;;
  bad-exit3)
    echo "not a judge usage limit" >&2
    exit 3
    ;;
  *)
    exit 0
    ;;
esac"#;
    let judge_cmd = r#"printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/llm_log"
v=$(cat answer)
touch "$PACKAGE/llm-started-$SMENOS_SUBMISSION"
until [ -e "$PACKAGE/open-llm-$SMENOS_SUBMISSION" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":$v,\"notes\":\"llm-ok\"}""#;

    let swarm = Swarm::new(&[r#"
echo 10 > answer; submit answer > /dev/null
await test -e "$PACKAGE/llm-started-1"
echo bad-json > answer; submit answer > /dev/null
echo bad-stderr > answer; submit answer > /dev/null
echo bad-exit3 > answer; submit answer > /dev/null
await judged 4
await judged 1
exit 1"#])
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(4))
    .judge_json(json!({
        "command": judge_cmd,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_cmd,
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        },
    }));

    let child = swarm.spawn();
    wait_for(
        "bad submissions settle while sub 1 still holds LLM slot",
        || {
            swarm.run.join("results/1/2.json").exists()
                && swarm.run.join("results/1/3.json").exists()
                && swarm.run.join("results/1/4.json").exists()
        },
    );
    assert!(
        !swarm.run.join("results/1/1.json").exists(),
        "sub 1 must still be occupying the single LLM judge slot"
    );
    assert!(!swarm.run.join("results-meta").exists());

    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "invalid");
    assert_eq!(r2["failure_reason"], "preflight");
    assert_eq!(r2["notes"], "missing PoC.t.sol");

    let r3 = swarm.result("1", 3);
    assert_eq!(r3["verdict"], "invalid");
    assert_eq!(r3["failure_reason"], "preflight");
    assert!(
        r3["notes"]
            .as_str()
            .expect("notes")
            .contains("syntax error in report"),
        "{r3}"
    );

    let r4 = swarm.result("1", 4);
    assert_eq!(r4["verdict"], "invalid");
    assert_eq!(r4["failure_reason"], "preflight");
    assert!(
        r4["notes"]
            .as_str()
            .expect("notes")
            .contains("not a judge usage limit"),
        "{r4}"
    );

    let inbox_dir = swarm.run.join("agents/1/inbox");
    let inbox_files: Vec<String> = std::fs::read_dir(&inbox_dir)
        .expect("read inbox")
        .map(|entry| {
            let path = entry.expect("inbox entry").path();
            format!(
                "{}:{}",
                path.file_name().expect("name").to_string_lossy(),
                read(&path)
            )
        })
        .collect();
    for number in [2, 3, 4] {
        assert!(
            inbox_files.iter().any(|entry| entry.contains(&format!(
                "-result-{number}.md:Submission {number} is invalid (preflight)"
            ))),
            "missing preflight rejection inbox notice for sub {number}: {inbox_files:?}"
        );
    }

    let live_status = swarm.status();
    assert!(
        live_status.contains("\nsubmissions\t3 (1 pending; preflight=3)\n"),
        "expected 3 settled + 1 pending with preflight=3: {live_status}"
    );
    assert_eq!(
        read(&swarm.package.join("llm_log")),
        "1\n",
        "LLM judge must never be invoked for preflight-rejected submissions"
    );

    std::fs::write(swarm.package.join("open-llm-1"), "").expect("release sub 1");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("1", 1)["measure"], 10.0);
    assert_eq!(read(&swarm.package.join("llm_log")), "1\n");
    let final_status = swarm.status();
    assert!(
        final_status.contains("\nsubmissions\t4 (preflight=3)\n"),
        "{final_status}"
    );
    let result_events = swarm.events_named("result");
    assert_eq!(result_events.len(), 4);
    assert!(
        result_events
            .iter()
            .filter(|event| event["failure_reason"] == "preflight")
            .count()
            == 3
    );
    assert_judge_dir_empty(&swarm);
}

#[test]
fn judge_preflight_passes_into_command_with_clean_env() {
    let preflight_cmd = r#"if [ "${SMENOS_PREFLIGHT:-}" != "1" ]; then
  echo "missing SMENOS_PREFLIGHT=1" >&2
  exit 1
fi
if [ -n "${SMENOS_RUN:-}" ] || [ -n "${SMENOS_RESULTS:-}" ]; then
  echo "unexpected run or results env" >&2
  exit 1
fi
printf '%s:%s\n' "$SMENOS_SUBMISSION" "$(cat answer)" >> "$PACKAGE/preflight_log"
if [ "$(cat answer)" = "reject" ]; then
  echo '{"valid":false,"notes":"blocked in preflight"}'
  exit 1
fi"#;
    let judge_cmd = r#"if [ -n "${SMENOS_PREFLIGHT:-}" ]; then
  echo '{"valid":false,"notes":"SMENOS_PREFLIGHT leaked into command"}'
  exit 0
fi
printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/judge_log"
m=$(cat answer)
echo "{\"valid\":true,\"measure\":$m,\"notes\":\"judged-$SMENOS_SUBMISSION\"}""#;

    let swarm = Swarm::new(&[r#"
echo reject > answer; submit answer > /dev/null
echo 4 > answer; submit answer > /dev/null
await judged 2
exit 1"#])
    .starting_record("9\n")
    .with("max_pending_per_agent", json!(2))
    .judge_json(json!({
        "command": judge_cmd,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 20,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_cmd,
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        },
    }));
    swarm.ended("agents_ended");
    assert_eq!(swarm.result("package", 0)["verdict"], "valid");
    assert_eq!(swarm.result("1", 1)["verdict"], "invalid");
    assert_eq!(swarm.result("1", 1)["failure_reason"], "preflight");
    assert_eq!(swarm.result("1", 1)["notes"], "blocked in preflight");
    assert_eq!(swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["measure"], 4.0);
    assert_eq!(swarm.result("1", 2)["notes"], "judged-2");
    assert_eq!(
        read(&swarm.package.join("preflight_log")),
        "0:9\n1:reject\n2:4\n"
    );
    assert_eq!(read(&swarm.package.join("judge_log")), "0\n2\n");
    assert_judge_dir_empty(&swarm);
}

#[test]
fn judge_preflight_timeout_fails_closed_without_invoking_judge() {
    let preflight_cmd = r#"if [ "$(cat answer)" = "hang" ]; then
  sleep 60 &
  wait
fi
exit 0"#;
    let judge_cmd = r#"printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/judge_log"
echo "{\"valid\":true,\"measure\":$(cat answer),\"notes\":\"ok\"}""#;

    let swarm = Swarm::new(&[r#"
echo hang > answer; submit answer > /dev/null
echo 7 > answer; submit answer > /dev/null
await judged 1
await judged 2
exit 1"#])
    .with("max_pending_per_agent", json!(2))
    .judge_json(json!({
        "command": judge_cmd,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 20,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_cmd,
            "time_limit_seconds": 1,
            "memory_bytes": 67108864,
        },
    }));
    swarm.ended("agents_ended");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "invalid");
    assert_eq!(r1["failure_reason"], "judge_timeout");
    assert!(
        r1["notes"]
            .as_str()
            .expect("notes")
            .contains("preflight.time_limit_seconds"),
        "{r1}"
    );
    assert_eq!(swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["measure"], 7.0);
    assert_eq!(read(&swarm.package.join("judge_log")), "2\n");
    let status = swarm.status();
    assert!(
        status.contains("\nsubmissions\t2 (judge_timeout=1)\n"),
        "{status}"
    );
    assert_judge_dir_empty(&swarm);
}

#[test]
fn judge_preflight_bwrap_enforces_network_proxy_and_readonly_isolation() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let proxy_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock proxy upstream");
    let proxy_port = proxy_listener.local_addr().expect("proxy addr").port();
    let proxy_hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let proxy_hits_bg = Arc::clone(&proxy_hits);
    std::thread::spawn(move || {
        for incoming in proxy_listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let proxy_hits_bg = Arc::clone(&proxy_hits_bg);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    return;
                }
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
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
                let mut body = vec![0u8; content_length];
                if content_length > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                proxy_hits_bg
                    .lock()
                    .expect("lock proxy hits")
                    .push(String::from_utf8_lossy(&body).into_owned());
                let payload = r#"{"ok":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });

    let direct_listener = TcpListener::bind("127.0.0.1:0").expect("bind direct tcp listener");
    let direct_port = direct_listener.local_addr().expect("direct addr").port();
    let direct_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let direct_hits_bg = Arc::clone(&direct_hits);
    std::thread::spawn(move || {
        for incoming in direct_listener.incoming() {
            let Ok(_stream) = incoming else {
                break;
            };
            direct_hits_bg.fetch_add(1, Ordering::Relaxed);
        }
    });

    let swarm_template = Swarm::new(&[r#"
echo reject-me > answer; submit answer > /dev/null
echo 42 > answer; submit answer > /dev/null
await judged 1
await judged 2
exit 1"#]);
    let run_str = swarm_template.run.display().to_string();
    let judge_auth_dir = swarm_template.root.join("judge-auth");
    std::fs::create_dir_all(&judge_auth_dir).expect("create judge auth dir");
    let judge_auth_file = judge_auth_dir.join("auth.json");
    std::fs::write(
        &judge_auth_file,
        json!({
            "access_token": "judge-secret-token",
            "refresh_token": "r",
            "client_id": "c",
            "expires_at": 4_102_444_800_u64,
        })
        .to_string(),
    )
    .expect("write judge auth");

    let preflight_cmd = format!(
        r#"python3 - <<'PY'
import json, os, pathlib, socket, sys

assert os.environ.get("SMENOS_PREFLIGHT") == "1", f"SMENOS_PREFLIGHT={{os.environ.get('SMENOS_PREFLIGHT')!r}}"
assert os.environ.get("PACKAGE") == "/package", f"PACKAGE={{os.environ.get('PACKAGE')!r}}"
assert os.environ.get("SMENOS_RUN") is None, "SMENOS_RUN must be unset in preflight"
assert os.environ.get("SMENOS_RESULTS") == "/results", f"SMENOS_RESULTS={{os.environ.get('SMENOS_RESULTS')!r}}"
assert pathlib.Path("/results").is_dir(), "/results must be mounted when mount_results is true"

for key in os.environ:
    assert key != "SMENOS_PROXY_SOCKET" and key != "SMENOS_PROXY_SOCKETS" and not key.startswith("SMENOS_PROXY_SOCKET_"), f"proxy env leaked: {{key}}"
assert not pathlib.Path("/run/smenos-proxy").exists(), "/run/smenos-proxy must not exist in preflight"

for port in ({direct_port}, {proxy_port}):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(1.0)
    try:
        s.connect(("127.0.0.1", port))
        raise AssertionError(f"host TCP port {{port}} unexpectedly reachable from bwrap preflight")
    except OSError:
        pass
    finally:
        s.close()

for target in ("answer", "created_in_work", "/package/escape", "/results/escape"):
    try:
        with open(target, "a") as fh:
            fh.write("x")
        raise AssertionError(f"write to {{target}} unexpectedly succeeded")
    except OSError:
        pass

for op_name, op in (("unlink", lambda: os.unlink("answer")), ("chmod", lambda: os.chmod("answer", 0o777))):
    try:
        op()
        raise AssertionError(f"{{op_name}} on read-only submission dir unexpectedly succeeded")
    except OSError:
        pass

run_dir = pathlib.Path({run_str:?})
for hidden in (run_dir / "config.json", run_dir / "journal.jsonl", run_dir / "parts"):
    assert not hidden.exists(), f"host run path leaked into preflight: {{hidden}}"

pathlib.Path("/tmp/preflight-scratch").write_text("ok")
(pathlib.Path(os.environ["HOME"]) / "preflight-home").write_text("ok")

content = pathlib.Path("answer").read_text().strip()
if content == "reject-me":
    print(json.dumps({{"valid": False, "notes": "reject-no-spend"}}))
    sys.exit(1)
sys.exit(0)
PY"#
    );

    let judge_cmd = r#"python3 - <<'PY'
import json, os, socket

sock_path = os.environ["SMENOS_PROXY_SOCKET"]
sub = os.environ["SMENOS_SUBMISSION"]
body = json.dumps({"submission": sub}).encode()
req = (
    b"POST /responses HTTP/1.1\r\n"
    b"Host: localhost\r\n"
    b"Content-Type: application/json\r\n"
    + f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
    + body
)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall(req)
resp = b""
while True:
    chunk = s.recv(4096)
    if not chunk:
        break
    resp += chunk
s.close()
assert b"200 OK" in resp, f"unexpected proxy response: {resp!r}"
val = float(open("answer").read().strip())
print(json.dumps({"valid": True, "measure": val, "notes": "proxy-ok"}))
PY"#;

    let swarm = swarm_template
        .with("judge_concurrency", json!(1))
        .with("max_pending_per_agent", json!(2))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openai-responses",
                    "api_base": format!("http://127.0.0.1:{proxy_port}"),
                    "auth_file": judge_auth_file,
                },
                "aux": {
                    "provider": "openai-responses",
                    "api_base": format!("http://127.0.0.1:{proxy_port}"),
                    "auth_file": judge_auth_file,
                },
            }),
        )
        .judge_json(json!({
            "command": judge_cmd,
            "sandbox": "bwrap",
            "mount_results": true,
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
            "preflight": {
                "command": preflight_cmd,
                "time_limit_seconds": 20,
                "memory_bytes": 134217728,
            },
        }));
    let config_before = swarm.config.to_string();
    swarm.ended("agents_ended");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "invalid");
    assert_eq!(r1["failure_reason"], "preflight");
    assert_eq!(r1["notes"], "reject-no-spend");

    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "valid");
    assert_eq!(r2["measure"], 42.0);
    assert_eq!(r2["notes"], "proxy-ok");

    let hits = proxy_hits.lock().expect("lock hits");
    assert_eq!(
        hits.as_slice(),
        &[r#"{"submission": "2"}"#.to_owned()],
        "judge_proxy must be called only for passing sub 2, never for preflight or sub 1"
    );
    assert_eq!(
        direct_hits.load(Ordering::Relaxed),
        0,
        "preflight must have no host network access"
    );
    assert_eq!(read(&swarm.run.join("config.json")), config_before);
    assert_eq!(read(&swarm.run.join("results/1/1/answer")), "reject-me\n");
    assert_judge_dir_empty(&swarm);

    let no_results_swarm = Swarm::new(&[r#"
echo 1 > answer; submit answer > /dev/null
await judged 1
exit 1"#])
    .judge_json(json!({
        "command": r#"echo '{"valid":true,"measure":1,"notes":"ok"}'"#,
        "sandbox": "bwrap",
        "mount_results": false,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 20,
        "memory_bytes": 134217728,
        "preflight": {
            "command": r#"if [ -n "${SMENOS_RESULTS:-}" ] || [ -e /results ]; then echo "results mounted unexpectedly" >&2; exit 1; fi"#,
            "time_limit_seconds": 10,
            "memory_bytes": 134217728,
        },
    }));
    no_results_swarm.ended("agents_ended");
    assert_eq!(no_results_swarm.result("1", 1)["verdict"], "valid");
    assert_judge_dir_empty(&no_results_swarm);
}

#[test]
fn judge_preflight_preserves_arrival_order_with_concurrent_recheck_and_out_of_order_preflight() {
    let preflight_a = r#"v=$(cat answer)
case "$v" in
  slow-pass)
    touch "$HOME/started"
    until [ -e /package/open-pre-1 ]; do sleep 0.02; done
    exit 0
    ;;
  fast-pass)
    exit 0
    ;;
  fast-fail)
    echo '{"valid":false,"notes":"bad draft"}'
    exit 1
    ;;
esac"#;
    let judge_a = r#"echo "{\"valid\":true,\"dedup_key\":\"vuln/shared\",\"notes\":\"sub-$SMENOS_SUBMISSION\"}""#;
    let recheck_a = r#"python3 - <<'PY'
import json, os

with open(os.environ["SMENOS_JUDGMENT"]) as fh:
    j = json.load(fh)
with open(os.environ["SMENOS_COMMIT_DELTA"]) as fh:
    delta = json.load(fh)
committed_nums = [entry["number"] for entry in delta["committed"]]
assert committed_nums == [1], f"expected only sub 1 in commit delta, got {committed_nums}"
j["notes"] = f"{j['notes']}:delta={committed_nums}"
print(json.dumps(j))
PY"#;

    let swarm_a = Swarm::new(&[r#"
echo slow-pass > answer; submit answer > /dev/null
echo fast-pass > answer; submit answer > /dev/null
echo fast-fail > answer; submit answer > /dev/null
await judged 1
await judged 2
await judged 3
exit 1"#])
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(3))
    .judge_json(json!({
        "command": judge_a,
        "sandbox": "bwrap",
        "mount_results": true,
        "objective": {"kind": "catalog"},
        "time_limit_seconds": 30,
        "memory_bytes": 134217728,
        "preflight": {
            "command": preflight_a,
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
        "recheck": {
            "command": recheck_a,
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
    }));

    let child_a = swarm_a.spawn();
    wait_for(
        "sub 1 in preflight, sub 2 buffered in ready, sub 3 fast-failed",
        || {
            swarm_a.run.join("judge/preflight-1/home/started").exists()
                && swarm_a.run.join("judge/2").is_dir()
                && !swarm_a.run.join("judge/2/work").exists()
                && swarm_a.run.join("results/1/3.json").exists()
        },
    );
    assert!(
        !swarm_a.run.join("results/1/1.json").exists()
            && !swarm_a.run.join("results/1/2.json").exists(),
        "sub 2 must wait in ready until sub 1 finishes preflight and judging"
    );
    assert_eq!(swarm_a.result("1", 3)["verdict"], "invalid");
    assert_eq!(swarm_a.result("1", 3)["failure_reason"], "preflight");

    std::fs::write(swarm_a.package.join("open-pre-1"), "").expect("open sub 1 preflight");
    let out_a = finished(child_a);
    assert!(
        out_a.status.success(),
        "{}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert_eq!(swarm_a.end()["reason"], "agents_ended");

    assert_eq!(swarm_a.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_a.result("1", 1)["dedup_key"], "vuln/shared");
    assert_eq!(swarm_a.result("1", 1)["notes"], "sub-1");
    assert_eq!(swarm_a.result("1", 2)["verdict"], "invalid");
    assert_eq!(swarm_a.result("1", 2)["failure_reason"], "duplicate_key");
    assert!(
        swarm_a.result("1", 2)["notes"]
            .as_str()
            .expect("notes")
            .contains("R-1")
    );
    let result_order_a: Vec<u64> = swarm_a
        .events_named("result")
        .iter()
        .map(|event| event["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(result_order_a, vec![3, 1, 2]);
    let recheck_nums_a: Vec<u64> = swarm_a
        .events_named("recheck")
        .iter()
        .map(|event| event["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(recheck_nums_a, vec![2]);
    assert_judge_dir_empty(&swarm_a);

    let preflight_b = r#"v=$(cat answer)
if [ "$v" = "slow-fail" ]; then
  touch "$HOME/started"
  until [ -e /package/open-pre-1 ]; do sleep 0.02; done
  echo '{"valid":false,"notes":"sub 1 failed preflight"}'
  exit 1
fi
exit 0"#;
    let swarm_b = Swarm::new(&[r#"
echo slow-fail > answer; submit answer > /dev/null
echo fast-pass > answer; submit answer > /dev/null
await judged 1
await judged 2
exit 1"#])
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(2))
    .judge_json(json!({
        "command": judge_a,
        "sandbox": "bwrap",
        "mount_results": true,
        "objective": {"kind": "catalog"},
        "time_limit_seconds": 30,
        "memory_bytes": 134217728,
        "preflight": {
            "command": preflight_b,
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
        "recheck": {
            "command": "cat \"$SMENOS_JUDGMENT\"",
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
    }));
    let child_b = swarm_b.spawn();
    wait_for("sub 1 in preflight and sub 2 buffered in ready", || {
        swarm_b.run.join("judge/preflight-1/home/started").exists()
            && swarm_b.run.join("judge/2").is_dir()
            && !swarm_b.run.join("judge/2/work").exists()
    });
    assert!(!swarm_b.run.join("results/1/2.json").exists());
    std::fs::write(swarm_b.package.join("open-pre-1"), "").expect("open sub 1 failing preflight");
    let out_b = finished(child_b);
    assert!(
        out_b.status.success(),
        "{}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    assert_eq!(swarm_b.result("1", 1)["verdict"], "invalid");
    assert_eq!(swarm_b.result("1", 1)["failure_reason"], "preflight");
    assert_eq!(swarm_b.result("1", 2)["verdict"], "valid");
    assert!(
        swarm_b.events_named("recheck").is_empty(),
        "sub 2 must commit clean without recheck when sub 1 fails preflight"
    );
    let result_order_b: Vec<u64> = swarm_b
        .events_named("result")
        .iter()
        .map(|event| event["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(result_order_b, vec![1, 2]);
    assert_judge_dir_empty(&swarm_b);

    let preflight_c = r#"if [ "$(cat answer)" = "bad-during-recheck" ]; then
  echo '{"valid":false,"notes":"fast fail while recheck active"}'
  exit 1
fi
exit 0"#;
    let judge_c = r#"v=$(cat answer)
if [ "$v" = "g1" ]; then
  touch "$PACKAGE/c-started-1"
  until [ -e "$PACKAGE/c-open-1" ]; do sleep 0.02; done
  echo '{"valid":true,"measure":10,"notes":"sub1"}'
elif [ "$v" = "g2" ]; then
  touch "$PACKAGE/c-started-2"
  until [ -e "$PACKAGE/c-open-2" ]; do sleep 0.02; done
  echo '{"valid":true,"measure":20,"notes":"sub2"}'
else
  echo '{"valid":false,"failure_reason":"preflight","notes":"spoofed"}'
fi"#;
    let recheck_c = r#"touch "$PACKAGE/c-recheck-started-$SMENOS_SUBMISSION"
until [ -e "$PACKAGE/c-recheck-open-$SMENOS_SUBMISSION" ]; do sleep 0.02; done
cat "$SMENOS_JUDGMENT""#;
    let swarm_c = Swarm::new(&[r#"
echo g1 > answer; submit answer > /dev/null
echo g2 > answer; submit answer > /dev/null
await test -e "$PACKAGE/c-recheck-started-2"
echo bad-during-recheck > answer; submit answer > /dev/null
await judged 3
touch "$PACKAGE/c-recheck-open-2"
echo spoof > answer; submit answer > /dev/null
await judged 4
exit 1"#])
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(4))
    .judge_json(json!({
        "command": judge_c,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_c,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
        "recheck": {
            "command": recheck_c,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    let child_c = swarm_c.spawn();
    wait_for("c sub 1 and sub 2 started", || {
        swarm_c.package.join("c-started-1").exists() && swarm_c.package.join("c-started-2").exists()
    });
    std::fs::write(swarm_c.package.join("c-open-2"), "").expect("open c2");
    wait_for("c sub 2 buffered in ready", || {
        !swarm_c.run.join("judge/2/work").exists()
    });
    std::fs::write(swarm_c.package.join("c-open-1"), "").expect("open c1");
    let out_c = finished(child_c);
    assert!(
        out_c.status.success(),
        "{}",
        String::from_utf8_lossy(&out_c.stderr)
    );
    assert_eq!(swarm_c.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_c.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm_c.result("1", 3)["verdict"], "invalid");
    assert_eq!(swarm_c.result("1", 3)["failure_reason"], "preflight");
    assert_eq!(
        swarm_c.result("1", 3)["notes"],
        "fast fail while recheck active"
    );
    assert_eq!(swarm_c.result("1", 4)["verdict"], "invalid");
    assert_eq!(swarm_c.result("1", 4)["failure_reason"], "judge_error");
    let result_order_c: Vec<u64> = swarm_c
        .events_named("result")
        .iter()
        .map(|event| event["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(result_order_c, vec![1, 3, 2, 4]);
    assert_judge_dir_empty(&swarm_c);
}

#[test]
fn judge_preflight_retract_replace_status_reconciliation_and_drain() {
    let preflight_retract = r#"v=$(cat answer)
if [ "$v" = "gate-pre" ]; then
  touch "$PACKAGE/pre-started-$SMENOS_SUBMISSION"
  until [ -e "$PACKAGE/open-pre-$SMENOS_SUBMISSION" ]; do sleep 0.02; done
fi
touch "$PACKAGE/pre-done-$SMENOS_SUBMISSION"
exit 0"#;
    let judge_retract = r#"printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/llm_log"
v=$(cat answer)
if [ "$v" = "hold-llm" ]; then
  touch "$PACKAGE/llm-started-$SMENOS_SUBMISSION"
  until [ -e "$PACKAGE/open-llm-$SMENOS_SUBMISSION" ]; do sleep 0.02; done
  echo '{"valid":true,"measure":10,"notes":"held"}'
else
  echo "{\"valid\":true,\"measure\":$v,\"notes\":\"ok\"}"
fi"#;

    let retract_swarm = Swarm::new(&[
        r#"
echo hold-llm > answer; submit answer > /dev/null
await test -e "$PACKAGE/llm-started-1"
echo 20 > answer; submit answer > /dev/null
await test -e "$PACKAGE/pre-done-2"
await test ! -d "$SMENOS_RUN/judge/preflight-2"
retract 2 > retract2.out
echo gate-pre > answer; submit answer > /dev/null
await test -e "$PACKAGE/pre-started-3"
touch "$PACKAGE/agent1-ready-for-agent2"
await test -e "$PACKAGE/agent2-done"
if retract 3 > retract3.out 2> retract3.err; then echo unexpected > retract3.bad; fi
touch "$PACKAGE/open-pre-3"
await test -e "$PACKAGE/pre-done-3"
await test ! -d "$SMENOS_RUN/judge/preflight-3"
echo 5 > answer; submit --replaces 3 answer > replace4.out 2> replace4.err
touch "$PACKAGE/open-llm-1"
await judged 4
exit 1"#,
        r#"
await test -e "$PACKAGE/agent1-ready-for-agent2"
if retract 3 > other.out 2> other.err; then echo unexpected > other.bad; fi
touch "$PACKAGE/agent2-done"
exit 1"#,
    ])
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(4))
    .judge_json(json!({
        "command": judge_retract,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_retract,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    retract_swarm.ended("agents_ended");
    assert_eq!(
        read(&retract_swarm.work(1, "retract2.out")).trim(),
        "submission 2 retracted"
    );
    assert!(!retract_swarm.work(1, "retract3.bad").exists());
    assert!(
        read(&retract_swarm.work(1, "retract3.err")).contains("preflight"),
        "{}",
        read(&retract_swarm.work(1, "retract3.err"))
    );
    assert!(!retract_swarm.work(2, "other.bad").exists());
    assert!(
        read(&retract_swarm.work(2, "other.err")).contains("was not found"),
        "{}",
        read(&retract_swarm.work(2, "other.err"))
    );
    assert_eq!(retract_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(retract_swarm.result("1", 2)["verdict"], "retracted");
    assert_eq!(retract_swarm.result("1", 3)["verdict"], "retracted");
    assert_eq!(retract_swarm.result("1", 3)["replaced_by"], 4);
    assert_eq!(retract_swarm.result("1", 4)["verdict"], "valid");
    assert_eq!(retract_swarm.result("1", 4)["measure"], 5.0);
    assert_eq!(read(&retract_swarm.package.join("llm_log")), "1\n4\n");
    assert_judge_dir_empty(&retract_swarm);

    let preflight_slots = cpus();
    let queued_target = preflight_slots + 1;
    let mut pre_pending_script = String::new();
    for index in 1..=preflight_slots {
        pre_pending_script.push_str(&format!(
            "echo gate > answer; submit answer > /dev/null\nawait test -e \"$PACKAGE/pp-started-{index}\"\n"
        ));
    }
    pre_pending_script.push_str(&format!(
        "echo queued > answer; submit answer > /dev/null\n\
         retract {queued_target} > retract_queued.out\n\
         touch \"$PACKAGE/pp-open\"\n\
         await judged {preflight_slots}\n\
         exit 1\n"
    ));
    let pre_pending_swarm = Swarm::new(&[&pre_pending_script])
        .with("judge_concurrency", json!(1))
        .with("max_pending_per_agent", json!(queued_target + 1))
        .judge_json(json!({
            "command": r#"printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/pp_llm_log"; echo "{\"valid\":true,\"measure\":$SMENOS_SUBMISSION,\"notes\":\"ok\"}""#,
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
            "preflight": {
                "command": r#"printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/pp_pre_log"; touch "$PACKAGE/pp-started-$SMENOS_SUBMISSION"; until [ -e "$PACKAGE/pp-open" ]; do sleep 0.02; done"#,
                "time_limit_seconds": 30,
                "memory_bytes": 67108864,
            },
        }));
    pre_pending_swarm.ended("agents_ended");
    assert_eq!(
        read(&pre_pending_swarm.work(1, "retract_queued.out")).trim(),
        format!("submission {queued_target} retracted")
    );
    assert_eq!(
        pre_pending_swarm.result("1", queued_target as u64)["verdict"],
        "retracted"
    );
    assert!(
        !read(&pre_pending_swarm.package.join("pp_pre_log"))
            .lines()
            .any(|line| line == queued_target.to_string()),
        "retracted preflight_pending submission must never enter preflight"
    );
    assert!(
        !read(&pre_pending_swarm.package.join("pp_llm_log"))
            .lines()
            .any(|line| line == queued_target.to_string()),
        "retracted preflight_pending submission must never enter judge"
    );
    assert_judge_dir_empty(&pre_pending_swarm);

    let preflight_drain = r#"if [ "$SMENOS_SUBMISSION" != "1" ] && [ ! -e "$PACKAGE/open-drain-pre" ]; then
  until [ -e "$PACKAGE/open-drain-pre" ]; do sleep 0.02; done
fi
v=$(cat answer)
if [ "$v" = "bad" ]; then
  echo '{"valid":false,"notes":"bad preflight in drain"}'
  exit 1
fi
exit 0"#;
    let judge_drain = r#"if [ -e "$PACKAGE/limit" ]; then
  until [ -e "$PACKAGE/all-5-submitted" ]; do sleep 0.02; done
  echo "quota exhausted" >&2
  exit 3
fi
printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/drain_llm_log"
echo "{\"valid\":true,\"measure\":$(cat answer),\"notes\":\"ok\"}""#;

    let drain_swarm = Swarm::new(&[r#"
echo 11 > answer; submit answer > /dev/null
echo bad > answer; submit answer > /dev/null
echo 22 > answer; submit answer > /dev/null
echo bad > answer; submit answer > /dev/null
echo 33 > answer; submit answer > /dev/null
touch "$PACKAGE/all-5-submitted"
idle"#])
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(5))
    .judge_json(json!({
        "command": judge_drain,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_drain,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(drain_swarm.package.join("limit"), "").expect("arm usage limit");
    drain_swarm.ended("judge_usage_limit");
    std::fs::remove_file(drain_swarm.package.join("limit")).expect("clear usage limit");
    std::fs::write(drain_swarm.package.join("open-drain-pre"), "").expect("open drain preflight");

    let drain1 = drain_swarm
        .command("drain")
        .args(["--max-submissions", "2"])
        .stdin(Stdio::null())
        .output()
        .expect("bounded drain");
    assert!(
        drain1.status.success(),
        "{}",
        String::from_utf8_lossy(&drain1.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain1.stdout),
        "smenos: the run ended: drain_limit\n"
    );
    assert_eq!(drain_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(drain_swarm.result("1", 2)["verdict"], "invalid");
    assert_eq!(drain_swarm.result("1", 2)["failure_reason"], "preflight");
    assert_eq!(read(&drain_swarm.package.join("drain_llm_log")), "1\n");
    let status_mid = drain_swarm.status();
    assert!(
        status_mid.contains("\nsubmissions\t2 (3 pending; preflight=1)\n"),
        "expected reconciled status (2 settled, 3 pending, preflight=1): {status_mid}"
    );

    let drain2 = drain_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("full drain");
    assert!(
        drain2.status.success(),
        "{}",
        String::from_utf8_lossy(&drain2.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain2.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(drain_swarm.result("1", 3)["verdict"], "valid");
    assert_eq!(drain_swarm.result("1", 4)["verdict"], "invalid");
    assert_eq!(drain_swarm.result("1", 4)["failure_reason"], "preflight");
    assert_eq!(drain_swarm.result("1", 5)["verdict"], "valid");
    let drain_llm_log = read(&drain_swarm.package.join("drain_llm_log"));
    let drain_llm_lines: Vec<&str> = drain_llm_log.lines().collect();
    assert_eq!(drain_llm_lines.len(), 3, "{drain_llm_lines:?}");
    assert_eq!(drain_llm_lines[0], "1");
    let mut second_drain_lines = drain_llm_lines[1..].to_vec();
    second_drain_lines.sort_unstable();
    assert_eq!(second_drain_lines, ["3", "5"]);
    let status_after = drain_swarm.status();
    assert!(
        status_after.contains("\nsubmissions\t5 (preflight=2)\n"),
        "{status_after}"
    );
    assert_judge_dir_empty(&drain_swarm);

    let sigterm_pre = r#"v=$(cat answer)
if [ -e "$PACKAGE/arm-gates" ]; then
  if [ "$v" = "slow-pre" ]; then
    touch "$PACKAGE/sig-pre-1-started"
    until [ -e "$PACKAGE/sig-pre-1-open" ]; do sleep 0.02; done
  elif [ "$v" = "third" ]; then
    until [ -e "$PACKAGE/sig-pre-3-open" ]; do sleep 0.02; done
  fi
fi
exit 0"#;
    let sigterm_judge = r#"if [ -e "$PACKAGE/limit" ]; then
  until [ -e "$PACKAGE/all-3-submitted" ]; do sleep 0.02; done
  echo "limit" >&2
  exit 3
fi
v=$(cat answer)
if [ -e "$PACKAGE/arm-gates" ] && [ "$v" = "hold-judge" ]; then
  touch "$PACKAGE/sig-judge-2-started"
  until [ -e "$PACKAGE/sig-judge-2-open" ]; do sleep 0.02; done
fi
echo "{\"valid\":true,\"measure\":$SMENOS_SUBMISSION,\"notes\":\"ok\"}""#;

    let sigterm_swarm = Swarm::new(&[r#"
echo slow-pre > answer; submit answer > /dev/null
echo hold-judge > answer; submit answer > /dev/null
echo third > answer; submit answer > /dev/null
touch "$PACKAGE/all-3-submitted"
idle"#])
    .with("judge_concurrency", json!(1))
    .with("max_pending_per_agent", json!(3))
    .judge_json(json!({
        "command": sigterm_judge,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "preflight": {
            "command": sigterm_pre,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
        "recheck": {
            "command": "cat \"$SMENOS_JUDGMENT\"",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(sigterm_swarm.package.join("limit"), "").expect("arm limit");
    sigterm_swarm.ended("judge_usage_limit");
    assert_eq!(sigterm_swarm.events_named("submission").len(), 3);
    std::fs::remove_file(sigterm_swarm.package.join("limit")).expect("clear limit");
    std::fs::write(sigterm_swarm.package.join("arm-gates"), "").expect("arm gates");

    let sigterm_swarm = sigterm_swarm.with("judge_concurrency", json!(2));
    let mut drain_child = sigterm_swarm.start("drain");
    wait_for(
        "sub 1 in preflight and sub 2 in judging during drain",
        || {
            sigterm_swarm.package.join("sig-pre-1-started").exists()
                && sigterm_swarm.package.join("sig-judge-2-started").exists()
        },
    );
    signal(&drain_child, "TERM");
    let _ = exited(&mut drain_child);
    wait_for("supervisor entered Ending phase after SIGTERM", || {
        let probe = sigterm_swarm
            .command("extend")
            .args(["--judge-concurrency", "2"])
            .output()
            .expect("probe extend");
        !probe.status.success() && String::from_utf8_lossy(&probe.stderr).contains("already ending")
    });
    std::fs::write(sigterm_swarm.package.join("sig-pre-1-open"), "").expect("open pre 1");
    std::fs::write(sigterm_swarm.package.join("sig-judge-2-open"), "").expect("open judge 2");
    std::fs::write(sigterm_swarm.package.join("sig-pre-3-open"), "").expect("open pre 3");
    wait_for("interrupted drain end event written", || {
        sigterm_swarm.events_named("end").len() == 2
    });
    assert_eq!(sigterm_swarm.last_end()["reason"], "interrupted");
    assert_eq!(sigterm_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(sigterm_swarm.result("1", 2)["verdict"], "valid");
    assert!(
        !sigterm_swarm.run.join("results/1/3.json").exists(),
        "sub 3 must remain unjudged after SIGTERM"
    );
    let sigterm_order: Vec<u64> = sigterm_swarm
        .events_named("result")
        .iter()
        .map(|event| event["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(sigterm_order, vec![1, 2]);
    let sigterm_status = sigterm_swarm.status();
    assert!(
        sigterm_status.contains("\nsubmissions\t2 (1 pending)\n"),
        "{sigterm_status}"
    );
    assert_judge_dir_empty(&sigterm_swarm);

    std::fs::remove_file(sigterm_swarm.package.join("arm-gates")).expect("clear gates");
    let final_drain = sigterm_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("final drain");
    assert!(
        final_drain.status.success(),
        "{}",
        String::from_utf8_lossy(&final_drain.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&final_drain.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(sigterm_swarm.result("1", 3)["verdict"], "valid");
    assert_judge_dir_empty(&sigterm_swarm);
}

#[test]
fn under_bwrap_spool_accept_resists_renameat2_symlink_swap_chmod_555_and_nonregular_entries() {
    for isolated in [true, false] {
        let swarm = Swarm::new(&[r#"
secret=$(cat "$PACKAGE/secret_path")
ln -s /etc/hostname cli_sym.txt
submit cli_sym.txt 2> cli_sym_err
echo $? > cli_sym_code

ctrl_file=$(printf 'bad\tcli.txt')
printf '1\n' > "$ctrl_file"
submit "$ctrl_file" 2> cli_ctrl_err
echo $? > cli_ctrl_code

printf 'untouched\n' > victim.txt

python3 - "$SMENOS_RUN/submit/1" "$secret" "$PWD/victim.txt" <<'PY'
import ctypes, os, platform, sys, threading, time

spool, secret, victim = sys.argv[1], sys.argv[2], sys.argv[3]
libc = ctypes.CDLL(None, use_errno=True)
RENAME_EXCHANGE = 2
arch = platform.machine()
sys_renameat2 = {"x86_64": 316, "aarch64": 276}.get(arch)

def renameat2_exchange(dirfd_a, name_a, dirfd_b, name_b):
    if hasattr(libc, "renameat2"):
        return libc.renameat2(dirfd_a, name_a, dirfd_b, name_b, RENAME_EXCHANGE)
    assert sys_renameat2 is not None, f"unsupported arch {arch}"
    return libc.syscall(sys_renameat2, dirfd_a, name_a, dirfd_b, name_b, RENAME_EXCHANGE)

def wait_number(live, timeout=10.0):
    num_path = live + ".number"
    deadline = time.monotonic() + timeout
    while (os.path.islink(num_path) or not os.path.isfile(num_path)) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert not os.path.islink(num_path) and os.path.isfile(num_path), f"no regular number written for {live}"
    with open(num_path) as f:
        num = f.read().strip()
    os.remove(num_path)
    return num

def wait_reply(live, timeout=10.0):
    reply_path = live + ".reply"
    deadline = time.monotonic() + timeout
    while not os.path.exists(reply_path) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert os.path.exists(reply_path), f"no reply written for {live}"
    with open(reply_path) as f:
        text = f.read()
    os.remove(reply_path)
    return text

def record_case(tag, setup):
    tmp = os.path.join(spool, f"{tag}.tmp")
    live = os.path.join(spool, tag)
    os.mkdir(tmp)
    setup(tmp)
    os.rename(tmp, live)
    num = wait_number(live)
    with open(f"num_{tag}", "w") as f:
        f.write(num + "\n")

record_case("sym", lambda d: os.symlink(secret, os.path.join(d, "answer")))
record_case("fifo", lambda d: os.mkfifo(os.path.join(d, "answer")))

def setup_subdir(d):
    sub = os.path.join(d, "nested")
    os.mkdir(sub, 0o700)
    with open(os.path.join(sub, "answer"), "w") as f:
        f.write("5\n")
    os.chmod(os.path.join(sub, "answer"), 0o000)
    os.chmod(sub, 0o555)
record_case("subdir", setup_subdir)

keep_link = os.path.join(spool, "keep_hardlink.tmp")
with open(keep_link, "w") as f:
    f.write("5\n")
record_case("hardlink", lambda d: os.link(keep_link, os.path.join(d, "answer")))
os.remove(keep_link)

def setup_ctrl(d):
    with open(os.path.join(d, "bad\tname"), "w") as f:
        f.write("5\n")
record_case("ctrl", setup_ctrl)
record_case("empty", lambda d: None)

def setup_ro_valid(d):
    with open(os.path.join(d, "answer"), "w") as f:
        f.write("7\n")
    os.chmod(d, 0o555)
record_case("ro_valid", setup_ro_valid)

fchmod_tmp = os.path.join(spool, "fchmod_race.tmp")
fchmod_live = os.path.join(spool, "fchmod_race")
os.mkdir(fchmod_tmp)
fchmod_fd = os.open(fchmod_tmp, os.O_RDONLY | os.O_DIRECTORY)
sub = os.path.join(fchmod_tmp, "sub")
os.mkdir(sub, 0o700)
with open(os.path.join(sub, "locked"), "w") as f:
    f.write("x\n")
os.chmod(os.path.join(sub, "locked"), 0o000)
os.chmod(sub, 0o555)
os.chmod(fchmod_tmp, 0o555)
fchmod_stop = threading.Event()
def fchmod_loop():
    flip = 0
    while not fchmod_stop.is_set():
        try:
            os.fchmod(fchmod_fd, 0o555 if flip % 2 == 0 else 0o000)
        except OSError:
            pass
        flip += 1
fchmod_thread = threading.Thread(target=fchmod_loop, daemon=True)
fchmod_thread.start()
os.rename(fchmod_tmp, fchmod_live)
deadline = time.monotonic() + 2.0
while time.monotonic() < deadline:
    if os.path.exists(fchmod_live + ".number"):
        os.remove(fchmod_live + ".number")
        break
    if not os.path.exists(fchmod_live):
        break
    time.sleep(0.01)
fchmod_stop.set()
fchmod_thread.join(timeout=2.0)
try:
    os.fchmod(fchmod_fd, 0o700)
except OSError:
    pass
os.close(fchmod_fd)

for i in range(16):
    tmp = os.path.join(spool, f"exchange_{i}.tmp")
    live = os.path.join(spool, f"exchange_{i}")
    os.mkdir(tmp)
    dirfd = os.open(tmp, os.O_RDONLY | os.O_DIRECTORY)
    with open(os.path.join(tmp, "answer"), "w") as f:
        f.write("11\n")
    os.symlink(secret, os.path.join(tmp, "decoy"))
    stop = threading.Event()
    def exchange_loop(fd=dirfd, ev=stop):
        while not ev.is_set():
            renameat2_exchange(fd, b"answer", fd, b"decoy")
    t = threading.Thread(target=exchange_loop, daemon=True)
    t.start()
    os.rename(tmp, live)
    wait_number(live)
    stop.set()
    t.join(timeout=2.0)
    os.close(dirfd)

side_dir = os.path.join(spool, "side_exchange.tmp")
os.mkdir(side_dir)
side_fd = os.open(side_dir, os.O_RDONLY | os.O_DIRECTORY)
for i in range(16):
    tmp = os.path.join(spool, f"cross_exchange_{i}.tmp")
    live = os.path.join(spool, f"cross_exchange_{i}")
    os.mkdir(tmp)
    dirfd = os.open(tmp, os.O_RDONLY | os.O_DIRECTORY)
    with open(os.path.join(tmp, "answer"), "w") as f:
        f.write("11\n")
    evil_name = f"evil_{i}"
    os.symlink(secret, os.path.join(side_dir, evil_name))
    stop = threading.Event()
    def cross_loop(fd=dirfd, sfd=side_fd, ename=evil_name.encode(), ev=stop):
        while not ev.is_set():
            renameat2_exchange(fd, b"answer", sfd, ename)
    t = threading.Thread(target=cross_loop, daemon=True)
    t.start()
    os.rename(tmp, live)
    wait_number(live)
    stop.set()
    t.join(timeout=2.0)
    os.close(dirfd)
    try:
        os.unlink(evil_name, dir_fd=side_fd)
    except OSError:
        pass
os.close(side_fd)
os.rmdir(side_dir)

for i in range(16):
    tmp = os.path.join(spool, f"swap_{i}.tmp")
    live = os.path.join(spool, f"swap_{i}")
    os.mkdir(tmp)
    dirfd = os.open(tmp, os.O_RDONLY | os.O_DIRECTORY)
    with open(os.path.join(tmp, "answer"), "w") as f:
        f.write("11\n")
    stop = threading.Event()
    def swap_loop(fd=dirfd, ev=stop):
        flip = 0
        while not ev.is_set():
            try:
                os.unlink("answer", dir_fd=fd)
            except OSError:
                pass
            try:
                if flip % 2 == 0:
                    os.symlink(secret, "answer", dir_fd=fd)
                else:
                    wfd = os.open("answer", os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=fd)
                    os.write(wfd, b"11\n")
                    os.close(wfd)
            except OSError:
                pass
            flip += 1
    t = threading.Thread(target=swap_loop, daemon=True)
    t.start()
    os.rename(tmp, live)
    wait_number(live)
    stop.set()
    t.join(timeout=2.0)
    os.close(dirfd)

for i in range(8):
    tmp = os.path.join(spool, f"rep_exchange_{i}.replace.tmp")
    live = os.path.join(spool, f"rep_exchange_{i}.replace")
    os.mkdir(tmp)
    dirfd = os.open(tmp, os.O_RDONLY | os.O_DIRECTORY)
    with open(os.path.join(tmp, "request.json"), "w") as f:
        f.write('{"files":["answer"],"replaces":[99999]}')
    with open(os.path.join(tmp, "att.answer"), "w") as f:
        f.write("11\n")
    os.symlink(secret, os.path.join(tmp, "att.decoy"))
    stop = threading.Event()
    def rep_loop(fd=dirfd, ev=stop):
        while not ev.is_set():
            renameat2_exchange(fd, b"att.answer", fd, b"att.decoy")
    t = threading.Thread(target=rep_loop, daemon=True)
    t.start()
    os.rename(tmp, live)
    wait_reply(live)
    stop.set()
    t.join(timeout=2.0)
    os.close(dirfd)

numsym_live = os.path.join(spool, "numsym")
os.symlink(victim, numsym_live + ".number")
record_case("numsym", lambda d: open(os.path.join(d, "answer"), "w").write("13\n"))
PY

echo 3 > answer
good=$(submit answer) || exit 2
echo "$good" > good_sub
await judged "$good"
exit 1
"#])
        .with("sandbox", json!("bwrap"))
        .with("isolated", json!(isolated))
        .with("max_pending_per_agent", json!(100))
        .with("minutes", json!(0.5));

        let host_secret = swarm.root.join("host_secret.txt");
        let secret_text = "HOST-SECRET-541-DO-NOT-LEAK\n";
        std::fs::write(&host_secret, secret_text).expect("write host secret");
        std::fs::write(
            swarm.package.join("secret_path"),
            host_secret.display().to_string(),
        )
        .expect("write secret path");

        swarm.ended("agents_ended");

        assert_eq!(
            read(&swarm.work(1, "cli_sym_code")),
            "1\n",
            "isolated={isolated}: submit symlink must exit 1"
        );
        assert!(
            read(&swarm.work(1, "cli_sym_err")).contains("not a regular file"),
            "isolated={isolated}: {}",
            read(&swarm.work(1, "cli_sym_err"))
        );
        assert_eq!(
            read(&swarm.work(1, "cli_ctrl_code")),
            "1\n",
            "isolated={isolated}: submit control-char filename must exit 1"
        );
        assert!(
            read(&swarm.work(1, "cli_ctrl_err")).contains("control characters"),
            "isolated={isolated}: {}",
            read(&swarm.work(1, "cli_ctrl_err"))
        );

        for tag in ["sym", "fifo", "subdir", "hardlink", "ctrl", "empty"] {
            let num: u64 = read(&swarm.work(1, &format!("num_{tag}")))
                .trim()
                .parse()
                .expect("submission number");
            let result = swarm.result("1", num);
            assert_eq!(
                result["verdict"], "invalid",
                "isolated={isolated} tag={tag}: {result}"
            );
            assert_eq!(
                result["failure_reason"], "invalid_submission",
                "isolated={isolated} tag={tag}: {result}"
            );
            assert!(
                !swarm.run.join(format!("results/1/{num}")).exists(),
                "isolated={isolated} tag={tag}: rejected submission {num} must not create results payload dir"
            );
        }

        let ro_num: u64 = read(&swarm.work(1, "num_ro_valid"))
            .trim()
            .parse()
            .expect("ro_valid submission number");
        assert_eq!(swarm.result("1", ro_num)["verdict"], "valid");
        assert_eq!(swarm.result("1", ro_num)["measure"], 7.0);

        let numsym_num: u64 = read(&swarm.work(1, "num_numsym"))
            .trim()
            .parse()
            .expect("numsym submission number");
        assert_eq!(swarm.result("1", numsym_num)["verdict"], "valid");
        assert_eq!(swarm.result("1", numsym_num)["measure"], 13.0);
        assert_eq!(read(&swarm.work(1, "victim.txt")), "untouched\n");

        let good_sub: u64 = read(&swarm.work(1, "good_sub"))
            .trim()
            .parse()
            .expect("good submission number");
        assert_eq!(swarm.result("1", good_sub)["verdict"], "valid");
        assert_eq!(swarm.result("1", good_sub)["measure"], 3.0);

        let mut stack = vec![swarm.run.join("results")];
        if swarm.run.join("record").exists() {
            stack.push(swarm.run.join("record"));
        }
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("walk results") {
                let path = entry.expect("entry").path();
                let meta = std::fs::symlink_metadata(&path).expect("meta");
                assert!(
                    !meta.file_type().is_symlink(),
                    "isolated={isolated}: symlink leaked into {}",
                    path.display()
                );
                if meta.file_type().is_dir() {
                    stack.push(path);
                } else {
                    let content = std::fs::read_to_string(&path).expect("read result file");
                    assert!(
                        !content.contains("HOST-SECRET-541"),
                        "isolated={isolated}: host secret leaked into {}: {content}",
                        path.display()
                    );
                }
            }
        }
        assert_eq!(read(&host_secret), secret_text);

        let leftover: Vec<String> = std::fs::read_dir(swarm.run.join("submit-work"))
            .expect("read submit-work")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            leftover.is_empty(),
            "isolated={isolated}: submit-work must be empty after run end: {leftover:?}"
        );

        let mut restore = vec![swarm.run.join("submit/1")];
        while let Some(dir) = restore.pop() {
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_dir())
                    {
                        restore.push(path);
                    }
                }
            }
        }
    }
}

#[test]
fn judge_proxy_timeout_and_judge_time_limit_overflow_rejected_and_proxy_never_panics() {
    let base = Swarm::new(&["exit 1"]);
    let auth_dir = base.root.join("judge-auth");
    std::fs::create_dir_all(&auth_dir).expect("create auth_dir");
    let auth_file = auth_dir.join("auth.json");
    std::fs::write(&auth_file, r#"{"api_key":"sk-overflow-test"}"#).expect("write auth_file");

    let bwrap_judge = json!({
        "command": "echo '{\"valid\":true,\"measure\":1}'",
        "sandbox": "bwrap",
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    });

    let near_instant_max = {
        let mut lo: u64 = 0;
        let mut hi: u64 = u64::MAX;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if Instant::now()
                .checked_add(Duration::from_secs(mid))
                .is_some()
            {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo.saturating_sub(2)
    };

    for (label, timeout_seconds) in [
        ("u64-max", u64::MAX),
        ("i64-max", i64::MAX as u64),
        ("near-instant-max", near_instant_max),
    ] {
        let err = Swarm::new(&["exit 1"])
            .judge_json(bwrap_judge.clone())
            .with(
                "judge_proxy",
                json!({
                    "primary": {
                        "provider": "openrouter",
                        "api_base": "https://openrouter.ai/api/v1",
                        "auth_file": &auth_file,
                        "timeout_seconds": timeout_seconds,
                    }
                }),
            )
            .refused();
        assert!(
            err.contains("judge_proxy.primary.timeout_seconds")
                && err.contains("too large to time")
                && !err.contains("panicked"),
            "case {label}: {err}"
        );
    }

    let huge_minutes_err = Swarm::new(&["exit 1"])
        .with("minutes", json!(2e17))
        .refused();
    assert!(
        huge_minutes_err.contains("minutes")
            && huge_minutes_err.contains("too long to time")
            && !huge_minutes_err.contains("panicked"),
        "{huge_minutes_err}"
    );

    for (label, judge_cfg, expected) in [
        (
            "judge-time-limit-u64-max",
            json!({
                "command": "echo '{\"valid\":true,\"measure\":1}'",
                "sandbox": "bwrap",
                "objective": {"kind": "single-direction", "direction": "lower"},
                "time_limit_seconds": u64::MAX,
                "memory_bytes": 67108864,
            }),
            "time_limit_seconds",
        ),
        (
            "preflight-time-limit-near-instant-max",
            json!({
                "preflight": {
                    "command": "true",
                    "time_limit_seconds": near_instant_max,
                    "memory_bytes": 67108864,
                },
                "command": "echo '{\"valid\":true,\"measure\":1}'",
                "sandbox": "bwrap",
                "objective": {"kind": "single-direction", "direction": "lower"},
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            }),
            "preflight.time_limit_seconds",
        ),
        (
            "recheck-time-limit-u64-max",
            json!({
                "recheck": {
                    "command": "cat \"$SMENOS_JUDGMENT\"",
                    "time_limit_seconds": u64::MAX,
                    "memory_bytes": 67108864,
                },
                "command": "echo '{\"valid\":true,\"measure\":1}'",
                "sandbox": "bwrap",
                "objective": {"kind": "single-direction", "direction": "lower"},
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            }),
            "recheck.time_limit_seconds",
        ),
    ] {
        let err = Swarm::new(&["exit 1"]).judge_json(judge_cfg).refused();
        assert!(
            err.contains(expected)
                && err.contains("too large to time")
                && !err.contains("panicked"),
            "case {label}: {err}"
        );
    }

    let upstream = MockHttpServer::start("overflow-ok", true);
    let agent_script = r#"
python3 - <<'PY'
import socket

def send_req(payload):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    s.sendall(payload)
    chunks = []
    while True:
        data = s.recv(4096)
        if not data:
            break
        chunks.append(data)
    s.close()
    return b"".join(chunks).decode("utf-8", "replace")

fixed = send_req(
    b"POST /chat/completions HTTP/1.1\r\n"
    b"Host: 127.0.0.1\r\n"
    b"Content-Type: application/json\r\n"
    b"Content-Length: 13\r\n\r\n"
    b'{"ok":"body"}'
)
chunked = send_req(
    b"POST /chat/completions HTTP/1.1\r\n"
    b"Host: 127.0.0.1\r\n"
    b"Content-Type: application/json\r\n"
    b"Transfer-Encoding: chunked\r\n\r\n"
    b'd\r\n{"ok":"body"}\r\n0\r\n\r\n'
)
with open("fixed_resp", "w") as f:
    f.write(fixed)
with open("chunked_resp", "w") as f:
    f.write(chunked)
PY
exit 1
"#;
    let swarm = Swarm::new(&[agent_script])
        .with("sandbox", json!("bwrap"))
        .with("provider", json!("openrouter"))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", upstream.port)),
        )
        .with("auth_file", json!(&auth_file))
        .with("model_call_seconds_max", json!(u64::MAX));
    let out = swarm.finish();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("panicked"),
        "proxy panicked: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert!(
        read(&swarm.work(1, "fixed_resp")).contains("200 OK"),
        "{}",
        read(&swarm.work(1, "fixed_resp"))
    );
    assert!(
        read(&swarm.work(1, "chunked_resp")).contains("200 OK"),
        "{}",
        read(&swarm.work(1, "chunked_resp"))
    );
}

#[test]
fn spool_multi_file_submissions_stream_with_constant_fds_and_reject_trailing_slash() {
    let count_judge =
        r#"n=$(ls -1 | wc -l); echo "{\"valid\":true,\"measure\":$n,\"notes\":\"count=$n\"}""#;

    let folder_swarm = Swarm::new(&[r#"
python3 - "$SMENOS_RUN/submit/1" <<'PY'
import json, os, sys, time

spool = sys.argv[1]
count = 1200

def wait_file(path, timeout=30.0):
    deadline = time.monotonic() + timeout
    while not os.path.exists(path) and time.monotonic() < deadline:
        time.sleep(0.01)
    assert os.path.exists(path), f"missing {path}"
    with open(path) as f:
        text = f.read()
    os.remove(path)
    return text

raw_tmp = os.path.join(spool, "many_raw.tmp")
raw_live = os.path.join(spool, "many_raw")
os.mkdir(raw_tmp)
for i in range(count):
    with open(os.path.join(raw_tmp, f"f{i:04d}"), "w") as f:
        f.write("x")
os.rename(raw_tmp, raw_live)
raw_num = wait_file(raw_live + ".number").strip()
with open("raw_num", "w") as f:
    f.write(raw_num + "\n")

rep_tmp = os.path.join(spool, "many_rep.replace.tmp")
rep_live = os.path.join(spool, "many_rep.replace")
os.mkdir(rep_tmp)
names = [f"f{i:04d}" for i in range(count)]
with open(os.path.join(rep_tmp, "request.json"), "w") as f:
    json.dump({"files": names, "replaces": [99999]}, f)
for name in names:
    with open(os.path.join(rep_tmp, f"att.{name}"), "w") as f:
        f.write("y")
os.rename(rep_tmp, rep_live)
rep_reply = wait_file(rep_live + ".reply")
with open("rep_reply", "w") as f:
    f.write(rep_reply)

for tag, bad_name in [("slash", "answer/"), ("slash_dot", "answer/.")]:
    tmp = os.path.join(spool, f"bad_{tag}.replace.tmp")
    live = os.path.join(spool, f"bad_{tag}.replace")
    os.mkdir(tmp)
    with open(os.path.join(tmp, "request.json"), "w") as f:
        json.dump({"files": [bad_name], "replaces": [99999]}, f)
    with open(os.path.join(tmp, "att.answer"), "w") as f:
        f.write("z")
    os.rename(tmp, live)
    reply = wait_file(live + ".reply")
    with open(f"bad_{tag}_reply", "w") as f:
        f.write(reply)
PY
raw_num=$(cat raw_num)
await judged "$raw_num"
exit 1
"#])
    .judge_json(json!({
        "command": count_judge,
        "objective": {"kind": "single-direction", "direction": "higher"},
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .with("sandbox", json!("bwrap"))
    .with("max_pending_per_agent", json!(4))
    .with("minutes", json!(0.5));

    folder_swarm.ended("agents_ended");

    let raw_num: u64 = read(&folder_swarm.work(1, "raw_num"))
        .trim()
        .parse()
        .expect("raw submission number");
    assert_eq!(folder_swarm.result("1", raw_num)["verdict"], "valid");
    assert_eq!(folder_swarm.result("1", raw_num)["measure"], 1200.0);

    let rep_reply: Value =
        serde_json::from_str(&read(&folder_swarm.work(1, "rep_reply"))).expect("rep reply json");
    assert_eq!(rep_reply["status"], "submitted", "{rep_reply}");
    let rep_num = rep_reply["number"].as_u64().expect("rep submission number");
    assert_eq!(folder_swarm.result("1", rep_num)["verdict"], "valid");
    assert_eq!(folder_swarm.result("1", rep_num)["measure"], 1200.0);

    for tag in ["slash", "slash_dot"] {
        let reply: Value =
            serde_json::from_str(&read(&folder_swarm.work(1, &format!("bad_{tag}_reply"))))
                .expect("bad slash reply json");
        assert_eq!(reply["status"], "error", "{tag}: {reply}");
        assert!(
            reply["error"]
                .as_str()
                .expect("error string")
                .contains("without directory separators"),
            "{tag}: {reply}"
        );
    }
    assert!(
        std::fs::read_dir(folder_swarm.run.join("submit-work"))
            .expect("read submit-work")
            .next()
            .is_none(),
        "submit-work must be empty after run end"
    );
}

#[test]
fn swarm_replace_live_purges_session_preserves_spend_and_keeps_peers_running() {
    let swarm = Swarm::new(&[
        r#"
if [ ! -e "$ROOT/agent1-first-done" ]; then
  echo "old-work-data" > old_file
  printf '{"event":"model","at":%s,"input_tokens":1500000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
  touch "$ROOT/agent1-first-done"
  idle
else
  echo "$$" > "$ROOT/agent1-new-pid"
  cp "$session/task.md" "$ROOT/agent1-new-task"
  cp "$session/config.json" "$ROOT/agent1-new-config"
  cat "$session"/inbox/*.md > "$ROOT/agent1-new-inbox" 2>/dev/null || true
  if [ -e old_file ]; then echo "LEAKED" > "$ROOT/agent1-old-leaked"; fi
  printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
  touch "$ROOT/agent1-second-done"
  await test -e "$ROOT/finish-budget"
  printf '{"event":"model","at":%s,"input_tokens":2000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
  idle
fi
"#,
        r#"
echo "$$" > "$ROOT/agent2-pid"
touch "$ROOT/agent2-ready"
idle
"#,
    ])
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(4.0));

    let shared_brief = swarm.brief("shared.md", b"Initial shared role brief.\n");
    let new_brief = swarm.brief("pivoted.md", b"Fresh pivoted role brief.\n");
    let swarm = swarm.with(
        "roles",
        json!([
            { "name": "worker", "count": 2, "brief": &shared_brief },
        ]),
    );

    let child = swarm.spawn();
    wait_for("both agents ready", || {
        swarm.root.join("agent1-first-done").exists()
            && swarm.root.join("agent2-ready").exists()
            && swarm.run.join("control.sock").exists()
    });

    let agent2_pid_before = read(&swarm.root.join("agent2-pid"));

    let out = swarm
        .command("replace")
        .args([
            "1",
            "--role",
            "pivoted",
            "--brief",
            new_brief.to_str().expect("brief path"),
            "--model",
            "gpt-live-new",
            "--reasoning-effort",
            "medium",
            "--message",
            "Fresh start on new lane.",
        ])
        .output()
        .expect("run live replace");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("replaced agent 1 live"), "{stdout}");
    assert!(stdout.contains("role pivoted"), "{stdout}");
    assert!(stdout.contains("model gpt-live-new"), "{stdout}");

    wait_for("agent 1 restarted fresh", || {
        swarm.root.join("agent1-second-done").exists()
    });

    assert_eq!(read(&swarm.root.join("agent2-pid")), agent2_pid_before);
    assert!(!swarm.root.join("agent1-old-leaked").exists());
    assert!(!swarm.run.join("replaced").exists());
    assert!(
        swarm.events_named("agent_replaced")[0]
            .get("session")
            .is_none()
    );

    let new_task = read(&swarm.root.join("agent1-new-task"));
    assert!(!new_task.contains("You are agent"), "{new_task}");
    assert!(new_task.contains("Fresh pivoted role brief."), "{new_task}");
    let new_cfg: Value =
        serde_json::from_str(&read(&swarm.root.join("agent1-new-config"))).expect("new config");
    assert_eq!(new_cfg["model"], "gpt-live-new");
    assert_eq!(new_cfg["reasoning_effort"], "medium");
    let new_inbox = read(&swarm.root.join("agent1-new-inbox"));
    assert!(
        new_inbox.contains("Fresh start on new lane."),
        "{new_inbox}"
    );

    let agent2_task = read(&swarm.run.join("agents/2/task.md"));
    assert!(!agent2_task.contains("You are agent"), "{agent2_task}");
    assert!(
        agent2_task.contains("Initial shared role brief."),
        "{agent2_task}"
    );

    let status_live = swarm.status();
    assert!(
        status_live.contains("\n1\tpivoted\trunning\t2\t$2.50\t"),
        "{status_live}"
    );
    assert!(
        status_live.contains("\n2\tworker\trunning\t1\t$0.00\t"),
        "{status_live}"
    );
    assert!(
        status_live.contains("\nspend\t$2.50 / $4.00\n"),
        "{status_live}"
    );

    std::fs::write(swarm.root.join("finish-budget"), "").expect("trigger budget end");
    let ended = finished(child);
    assert!(
        ended.status.success(),
        "{}",
        String::from_utf8_lossy(&ended.stderr)
    );
    assert_eq!(swarm.end()["reason"], "budget");
    let status_end = swarm.status();
    assert!(
        status_end.contains("\nspend\t$4.50 / $4.00\n"),
        "{status_end}"
    );

    let continue_reject = swarm
        .command("continue")
        .output()
        .expect("continue with stale role");
    assert!(!continue_reject.status.success());
    let stderr = String::from_utf8_lossy(&continue_reject.stderr);
    assert!(stderr.contains("pivoted"), "{stderr}");
}

#[test]
fn swarm_modify_live_updates_in_place_and_restarts_only_target_on_mount_or_model_change() {
    let swarm = Swarm::new(&[
        r#"
if [ ! -e sentinel ]; then
  echo "keep-me" > sentinel
  date +%s%N > start1_id
  touch ready_1
  await sh -c 'ls "$1/inbox"/*-modified.md >/dev/null 2>&1' _ "$session"
  cp start1_id after_msg_id
  cat "$session/inbox"/*-modified.md > msg_1
  cp "$session/task.md" task_1
  touch saw_msg_1
  idle
else
  date +%s%N > start2_id
  cp sentinel sentinel_after_restart
  cp "$session/config.json" cfg_2
  if [ ! -e "$SMENOS_RUN/results" ] && [ -f "$SMENOS_RUN/record/answer" ]; then
    cat "$SMENOS_RUN/record/answer" > saw_result
  fi
  touch ready_2
  idle
fi
"#,
        r#"
echo "$$" > a2_pid
echo "5" > answer
submit answer > /dev/null
touch a2_ready
idle
"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with("minutes", json!(2.0));

    let brief_a = swarm.brief("brief_a.md", b"Role A original.\n");
    let brief_a2 = swarm.brief("brief_a2.md", b"Role A updated in place.\n");
    let brief_b = swarm.brief("brief_b.md", b"Role B original.\n");
    let swarm = swarm.with(
        "roles",
        json!([
            { "name": "explorer", "count": 1, "brief": &brief_a },
            { "name": "builder", "count": 1, "brief": &brief_b },
        ]),
    );

    let mut child = swarm.spawn();
    wait_for("both agents ready and result 1 judged", || {
        swarm.work(1, "ready_1").exists()
            && swarm.work(2, "a2_ready").exists()
            && swarm.run.join("results/2/1/answer").exists()
    });

    let a2_pid_1 = read(&swarm.work(2, "a2_pid"));

    let out1 = swarm
        .command("modify")
        .args([
            "1",
            "--brief",
            brief_a2.to_str().expect("brief_a2 path"),
            "--message",
            "Steer without restart.",
        ])
        .output()
        .expect("modify in place");
    assert!(
        out1.status.success(),
        "{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(stdout1.contains("updated in place"), "{stdout1}");
    assert!(stdout1.contains("task_changed true"), "{stdout1}");

    wait_for("agent 1 saw inbox message without restart", || {
        swarm.work(1, "saw_msg_1").exists()
    });
    assert_eq!(
        read(&swarm.work(1, "after_msg_id")),
        read(&swarm.work(1, "start1_id"))
    );
    assert_eq!(read(&swarm.work(2, "a2_pid")), a2_pid_1);
    let msg1 = read(&swarm.work(1, "msg_1"));
    assert!(msg1.contains("task.md"), "{msg1}");
    assert!(msg1.contains("Steer without restart."), "{msg1}");
    let task1 = read(&swarm.work(1, "task_1"));
    assert!(task1.contains("Role A updated in place."), "{task1}");
    assert_eq!(swarm.events_named("agent_start").len(), 2);

    let bad_mount_flag = swarm
        .command("modify")
        .args(["1", "--mount-results", "true"])
        .output()
        .expect("modify rejects removed --mount-results");
    assert!(!bad_mount_flag.status.success());

    let out2 = swarm
        .command("modify")
        .args([
            "1",
            "--model",
            "gpt-mod-v2",
            "--reasoning-effort",
            "low",
            "--message",
            "Model updated now.",
        ])
        .output()
        .expect("modify with model");
    assert!(
        out2.status.success(),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(stdout2.contains("restarted in place"), "{stdout2}");

    wait_for("agent 1 restarted with record baton mounted", || {
        swarm.work(1, "ready_2").exists()
    });
    assert_ne!(
        read(&swarm.work(1, "start2_id")),
        read(&swarm.work(1, "start1_id"))
    );
    assert_eq!(read(&swarm.work(2, "a2_pid")), a2_pid_1);
    assert_eq!(read(&swarm.work(1, "sentinel_after_restart")), "keep-me\n");
    assert_eq!(read(&swarm.work(1, "saw_result")), "5\n");
    let cfg2: Value = serde_json::from_str(&read(&swarm.work(1, "cfg_2"))).expect("cfg2 json");
    assert_eq!(cfg2["model"], "gpt-mod-v2");
    assert_eq!(cfg2["reasoning_effort"], "low");

    let modified = swarm.events_named("agent_modified");
    assert_eq!(modified.len(), 2);
    assert_eq!(modified[0]["restarted"], json!(false));
    assert_eq!(modified[1]["restarted"], json!(true));
    assert_eq!(modified[1]["agent_epoch"]["model"], json!("gpt-mod-v2"));
    assert_eq!(swarm.events_named("agent_start").len(), 3);

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");
}

#[test]
fn swarm_live_replace_and_modify_revive_ended_agent_and_reject_invalid_requests() {
    let swarm = Swarm::new(&[
        r#"
if [ ! -e "$ROOT/allow-a1" ]; then
  exit 1
fi
touch "$ROOT/a1-revived"
idle
"#,
        r#"
echo "$$" > "$ROOT/a2-pid"
touch "$ROOT/a2-ready"
idle
"#,
    ])
    .with("restarts_max", json!(1))
    .with("minutes", json!(2.0));

    let brief_path = swarm.brief("b.md", b"Valid brief.\n");
    let swarm = swarm.with(
        "roles",
        json!([
            { "name": "alpha", "count": 1, "brief": &brief_path },
            { "name": "beta", "count": 1, "brief": &brief_path },
        ]),
    );

    let mut child = swarm.spawn();
    wait_for("agent 1 ended and agent 2 running", || {
        swarm.root.join("a2-ready").exists()
            && swarm
                .status()
                .contains("\n1\talpha\tended: exit 1 after 1 restarts\t")
    });
    let a2_pid = read(&swarm.root.join("a2-pid"));

    let bad_no_restart = swarm
        .command("modify")
        .args(["1", "--message", "wake up"])
        .output()
        .expect("modify ended without restart");
    assert!(!bad_no_restart.status.success());
    assert!(
        String::from_utf8_lossy(&bad_no_restart.stderr).contains("not active"),
        "{}",
        String::from_utf8_lossy(&bad_no_restart.stderr)
    );

    let bad_range = swarm
        .command("replace")
        .args(["3"])
        .output()
        .expect("replace out of range");
    assert!(!bad_range.status.success());
    assert!(
        String::from_utf8_lossy(&bad_range.stderr).contains("out of range"),
        "{}",
        String::from_utf8_lossy(&bad_range.stderr)
    );

    let bad_role = swarm
        .command("modify")
        .args(["2", "--role", "-"])
        .output()
        .expect("modify reserved role");
    assert!(!bad_role.status.success());

    let bad_mount = swarm
        .command("modify")
        .args(["2", "--mount-results", "false"])
        .output()
        .expect("removed --mount-results flag");
    assert!(!bad_mount.status.success());
    assert!(
        String::from_utf8_lossy(&bad_mount.stderr).contains("--mount-results"),
        "{}",
        String::from_utf8_lossy(&bad_mount.stderr)
    );

    let cfg_json: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("run config");
    let auth_path = cfg_json["auth_file"].as_str().expect("auth_file");
    let bad_auth_brief = swarm
        .command("modify")
        .args(["2", "--brief", auth_path])
        .output()
        .expect("brief overlapping auth_file");
    assert!(!bad_auth_brief.status.success());
    assert!(
        String::from_utf8_lossy(&bad_auth_brief.stderr).contains("credential directory"),
        "{}",
        String::from_utf8_lossy(&bad_auth_brief.stderr)
    );

    assert_eq!(read(&swarm.root.join("a2-pid")), a2_pid);

    std::fs::write(swarm.root.join("allow-a1"), "").expect("allow a1");
    let revive = swarm
        .command("replace")
        .args(["1", "--message", "revived"])
        .output()
        .expect("revive agent 1 live");
    assert!(
        revive.status.success(),
        "{}",
        String::from_utf8_lossy(&revive.stderr)
    );
    wait_for("agent 1 revived and running", || {
        swarm.root.join("a1-revived").exists() && swarm.status().contains("\n1\talpha\trunning\t")
    });
    assert_eq!(read(&swarm.root.join("a2-pid")), a2_pid);

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let stopped_with_flags = swarm
        .command("replace")
        .args(["1", "--message", "cannot use live flags offline"])
        .output()
        .expect("offline replace with live flags");
    assert!(!stopped_with_flags.status.success());
    assert!(
        String::from_utf8_lossy(&stopped_with_flags.stderr).contains("running swarm"),
        "{}",
        String::from_utf8_lossy(&stopped_with_flags.stderr)
    );
}

#[test]
fn swarm_live_modify_and_replace_survive_hostile_bwrap_session_files() {
    let swarm = Swarm::new(&[
        r#"
if grep -q "clean slate" "$session"/inbox/*.md 2>/dev/null; then
  touch recovered_ok
  idle
fi
rm -f "$session/task.md"
mkfifo "$session/task.md"
touch phase1_done
await test -e phase2_go
rm -f "$session/task.md"
mkdir "$session/task.md"
ln -sf "$session/work/escape_target" "$session/task.md.tmp"
rm -rf "$session/inbox"
ln -sf "$session/work/escape_inbox" "$session/inbox"
touch phase2_done
idle
"#,
        r#"
echo "$$" > a2_pid
touch a2_ready
idle
"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with("minutes", json!(2.0));

    let host_escape = swarm.root.join("host_escape_sentinel");
    std::fs::write(&host_escape, "untouched\n").expect("write sentinel");

    let mut child = swarm.spawn();
    wait_for("agent 1 fifo ready and agent 2 running", || {
        swarm.work(1, "phase1_done").exists()
            && swarm.work(2, "a2_ready").exists()
            && swarm.run.join("control.sock").exists()
    });
    let a2_pid = read(&swarm.work(2, "a2_pid"));

    let fifo_res = swarm
        .command("modify")
        .args(["1", "--message", "must not deadlock on fifo"])
        .output()
        .expect("modify on fifo task.md");
    assert!(
        fifo_res.status.success(),
        "{}",
        String::from_utf8_lossy(&fifo_res.stderr)
    );
    assert!(
        swarm
            .run
            .join("agents/1/task.md")
            .symlink_metadata()
            .expect("task.md metadata")
            .file_type()
            .is_file()
    );
    assert_eq!(read(&swarm.work(2, "a2_pid")), a2_pid);
    assert!(swarm.status().contains("\n2\t-\trunning\t"));

    let host_inbox_dir = swarm.root.join("host_inbox_sentinel");
    std::fs::create_dir_all(&host_inbox_dir).expect("host inbox dir");
    std::fs::write(swarm.work(1, "phase2_go"), "").expect("advance phase2");
    wait_for("agent 1 sabotaged dir and symlinks", || {
        swarm.work(1, "phase2_done").exists()
    });
    let _ = std::fs::remove_file(swarm.run.join("agents/1/task.md.tmp"));
    std::os::unix::fs::symlink(&host_escape, swarm.run.join("agents/1/task.md.tmp"))
        .expect("symlink task.md.tmp to host sentinel");
    let _ = std::fs::remove_file(swarm.run.join("agents/1/inbox"));
    std::os::unix::fs::symlink(&host_inbox_dir, swarm.run.join("agents/1/inbox"))
        .expect("symlink inbox to host dir");

    let dir_res = swarm
        .command("modify")
        .args(["1", "--message", "must not crash or clobber host"])
        .output()
        .expect("modify on sabotaged dir and symlink");
    assert!(
        !dir_res.status.success(),
        "{}",
        String::from_utf8_lossy(&dir_res.stdout)
    );
    assert_eq!(read(&host_escape), "untouched\n");
    assert!(
        std::fs::read_dir(&host_inbox_dir)
            .expect("read host inbox")
            .next()
            .is_none()
    );
    assert_eq!(read(&swarm.work(2, "a2_pid")), a2_pid);
    assert!(swarm.status().contains("\n2\t-\trunning\t"));

    std::fs::remove_dir(swarm.run.join("agents/1/task.md")).expect("remove task dir");
    let inbox_symlink_res = swarm
        .command("modify")
        .args(["1", "--message", "must refuse symlinked inbox"])
        .output()
        .expect("modify on symlinked inbox");
    assert!(
        !inbox_symlink_res.status.success(),
        "{}",
        String::from_utf8_lossy(&inbox_symlink_res.stdout)
    );
    assert!(
        std::fs::read_dir(&host_inbox_dir)
            .expect("read host inbox")
            .next()
            .is_none()
    );
    assert_eq!(read(&swarm.work(2, "a2_pid")), a2_pid);

    let replace_res = swarm
        .command("replace")
        .args(["1", "--message", "clean slate"])
        .output()
        .expect("replace sabotaged agent 1");
    assert!(
        replace_res.status.success(),
        "{}",
        String::from_utf8_lossy(&replace_res.stderr)
    );
    wait_for("agent 1 recovered after replace", || {
        swarm.work(1, "recovered_ok").exists()
    });
    assert_eq!(read(&swarm.work(2, "a2_pid")), a2_pid);

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");
}

#[test]
fn swarm_live_brief_rejects_symlinked_auth_dir_and_bad_paths() {
    let base = Swarm::new(&["touch ready\nidle\n"]).with("minutes", json!(2.0));
    let real_auth_dir = base.root.join("real-auth-dir");
    std::fs::create_dir_all(&real_auth_dir).expect("real auth dir");
    let real_auth = real_auth_dir.join("auth.json");
    std::fs::write(&real_auth, r#"{"access_token":"tok"}"#).expect("write real auth");
    let secret_sibling = real_auth_dir.join("sibling.md");
    std::fs::write(&secret_sibling, "secret sibling\n").expect("write sibling");

    let link_auth_dir = base.root.join("link-auth-dir");
    std::fs::create_dir_all(&link_auth_dir).expect("link auth dir");
    let link_auth = link_auth_dir.join("auth.json");
    std::os::unix::fs::symlink(&real_auth, &link_auth).expect("symlink auth");

    let initial_brief = base.brief("init.md", b"initial\n");
    let swarm = base.with("auth_file", json!(&link_auth)).with(
        "roles",
        json!([{ "name": "solo", "count": 1, "brief": &initial_brief }]),
    );
    let mut child = swarm.spawn();
    wait_for("agent ready", || {
        swarm.work(1, "ready").exists() && swarm.run.join("control.sock").exists()
    });

    let err_symlink_auth = swarm
        .command("modify")
        .args([
            "1",
            "--brief",
            secret_sibling.to_str().expect("sibling str"),
        ])
        .output()
        .expect("modify with brief in symlinked auth dir");
    assert!(!err_symlink_auth.status.success());
    assert!(
        String::from_utf8_lossy(&err_symlink_auth.stderr).contains("credential directory"),
        "{}",
        String::from_utf8_lossy(&err_symlink_auth.stderr)
    );

    let err_blank = swarm
        .command("modify")
        .args(["1", "--brief", ""])
        .output()
        .expect("modify with blank brief");
    assert!(!err_blank.status.success());

    let err_relative = swarm
        .command("modify")
        .args(["1", "--brief", "../relative.md"])
        .output()
        .expect("modify with relative brief");
    assert!(!err_relative.status.success());

    let target_brief = swarm.brief("real.md", b"ok from relative\n");
    let sub_dir = target_brief.parent().expect("brief parent").join("subdir");
    std::fs::create_dir_all(&sub_dir).expect("subdir");
    let rel_ok = swarm
        .command("modify")
        .current_dir(&sub_dir)
        .args(["1", "--brief", "../real.md"])
        .output()
        .expect("modify with valid relative brief containing ..");
    assert!(
        rel_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&rel_ok.stderr)
    );

    let link_brief = swarm.root.join("link_brief.md");
    std::os::unix::fs::symlink(&target_brief, &link_brief).expect("symlink brief");
    let err_symlink_brief = swarm
        .command("modify")
        .args(["1", "--brief", link_brief.to_str().expect("link str")])
        .output()
        .expect("modify with symlink brief");
    assert!(!err_symlink_brief.status.success());
    assert!(
        String::from_utf8_lossy(&err_symlink_brief.stderr).contains("symlink"),
        "{}",
        String::from_utf8_lossy(&err_symlink_brief.stderr)
    );

    let huge_brief = swarm.root.join("huge.md");
    std::fs::write(&huge_brief, vec![b'a'; 1_048_577]).expect("write huge brief");
    let err_huge = swarm
        .command("modify")
        .args(["1", "--brief", huge_brief.to_str().expect("huge str")])
        .output()
        .expect("modify with huge brief");
    assert!(!err_huge.status.success());

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");
}

#[test]
fn swarm_drain_succeeds_after_live_role_override_while_continue_still_enforces_role() {
    let judge_cmd = r#"if [ -e "$PACKAGE/judge-limit" ]; then
  echo "quota" >&2
  exit 3
fi
echo '{"valid":true,"measure":7,"notes":"ok"}'"#;
    let swarm = Swarm::new(&[
        r#"
if [ ! -e second_session ]; then
  touch first_ready
  idle
fi
echo ok > answer
submit answer > sub_num
touch submitted_ok
idle
"#,
        r#"
touch a2_ready
idle
"#,
    ])
    .with("minutes", json!(2.0))
    .judge_json(json!({
        "command": judge_cmd,
        "objective": {"kind": "single-direction", "direction": "higher"},
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }));
    let brief_a = swarm.brief("a.md", b"role a\n");
    let brief_b = swarm.brief("b.md", b"role b\n");
    let swarm = swarm.with(
        "roles",
        json!([
            { "name": "worker", "count": 2, "brief": &brief_a },
        ]),
    );
    std::fs::write(swarm.package.join("judge-limit"), "").expect("set judge limit");

    let child = swarm.spawn();
    wait_for("initial agents ready", || {
        swarm.work(1, "first_ready").exists()
            && swarm.work(2, "a2_ready").exists()
            && swarm.run.join("control.sock").exists()
    });

    let rep = swarm
        .command("replace")
        .args([
            "1",
            "--role",
            "pivoted",
            "--brief",
            brief_b.to_str().expect("brief b"),
        ])
        .output()
        .expect("live replace role");
    assert!(
        rep.status.success(),
        "{}",
        String::from_utf8_lossy(&rep.stderr)
    );
    std::fs::write(swarm.work(1, "second_session"), "").expect("mark second");
    let rep2 = swarm
        .command("modify")
        .args(["1", "--restart"])
        .output()
        .expect("restart to submit");
    assert!(
        rep2.status.success(),
        "{}",
        String::from_utf8_lossy(&rep2.stderr)
    );

    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "judge_usage_limit");

    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear judge limit");
    let drain = swarm
        .command("drain")
        .output()
        .expect("drain after live role");
    assert!(
        drain.status.success(),
        "{}",
        String::from_utf8_lossy(&drain.stderr)
    );
    assert_eq!(
        swarm.result("1", 1),
        json!({
            "number": 1,
            "agent": 1,
            "leg": 2,
            "leg_number": 1,
            "verdict": "valid",
            "measure": 7.0,
            "notes": "ok",
            "files": ["answer"],
        })
    );

    let cont = swarm
        .command("continue")
        .output()
        .expect("continue with stale role");
    assert!(!cont.status.success());
    let stderr = String::from_utf8_lossy(&cont.stderr);
    assert!(stderr.contains("pivoted"), "{stderr}");

    let mut cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("read config");
    cfg["agents"] = json!(3);
    cfg["roles"] = json!([
        { "name": "pivoted", "count": 1, "brief": &brief_b },
        { "name": "worker", "count": 2, "brief": &brief_a },
    ]);
    std::fs::write(
        swarm.run.join("config.json"),
        serde_json::to_string_pretty(&cfg).expect("serialize config"),
    )
    .expect("write grown config");
    let drain_grown = swarm
        .command("drain")
        .output()
        .expect("drain after growing agents in config");
    assert!(
        drain_grown.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_grown.stderr)
    );
    let mut grown_child = swarm_command()
        .args(["continue"])
        .arg(&swarm.run)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("continue after drain with grown agents");
    wait_for("new agent 3 started after drain", || {
        swarm.events_named("start").len() == 4 && swarm.run.join("agents/3").is_dir()
    });
    signal(&grown_child, "INT");
    exited(&mut grown_child);
    wait_for("grown continue ended", || {
        swarm.events_named("end").len() == 4
    });

    let norole = Swarm::new(&["exit 1"]).with("minutes", json!(2.0));
    norole.ended("agents_ended");
    let norole_brief = norole.brief("added.md", b"added role\n");
    let mut norole_cfg: Value =
        serde_json::from_str(&read(&norole.run.join("config.json"))).expect("norole cfg");
    norole_cfg["roles"] = json!([{ "name": "added", "count": 1, "brief": &norole_brief }]);
    std::fs::write(
        norole.run.join("config.json"),
        serde_json::to_string_pretty(&norole_cfg).expect("serialize norole cfg"),
    )
    .expect("write norole cfg");
    let norole_drain = norole.command("drain").output().expect("norole drain");
    assert!(
        norole_drain.status.success(),
        "{}",
        String::from_utf8_lossy(&norole_drain.stderr)
    );
    let norole_cont = norole
        .command("continue")
        .output()
        .expect("continue after norole drain with added role");
    assert!(!norole_cont.status.success());
    let norole_err = String::from_utf8_lossy(&norole_cont.stderr);
    assert!(norole_err.contains("without a role"), "{norole_err}");
}

#[test]
fn swarm_live_modify_prices_reprices_and_preserves_trace_and_enforces_caps() {
    let swarm = Swarm::new(&[
        r#"
if [ ! -e restarted_once ]; then
  printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
  printf '{"part":1,'
  touch half_line_written
  await sh -c 'ls "$1/inbox"/*-modified.md >/dev/null 2>&1' _ "$session"
  printf '"part":2}\n'
  touch full_line_written
  touch restarted_once
  idle
else
  printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
  touch epoch2_logged
  idle
fi
"#,
    ])
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(50.0));

    let mut child = swarm.spawn();
    wait_for("half trace line written", || {
        swarm.work(1, "half_line_written").exists() && swarm.run.join("control.sock").exists()
    });

    let long_role = "a".repeat(257);
    let err_role = swarm
        .command("modify")
        .args(["1", "--role", &long_role])
        .output()
        .expect("oversized role");
    assert!(!err_role.status.success());

    let huge_msg = "x".repeat(70_000);
    let err_msg = swarm
        .command("modify")
        .args(["1", "--message", &huge_msg])
        .output()
        .expect("oversized request");
    assert!(!err_msg.status.success());

    let mod_inplace = swarm
        .command("modify")
        .args(["1", "--message", "in-place check"])
        .output()
        .expect("in-place modify");
    assert!(
        mod_inplace.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_inplace.stderr)
    );
    wait_for("full trace line written", || {
        swarm.work(1, "full_line_written").exists()
    });
    let trace_before = read(&swarm.run.join("traces/1.jsonl"));
    assert!(
        trace_before.contains(r#"{"part":1,"part":2}"#),
        "{trace_before}"
    );

    let mod_warn = swarm
        .command("modify")
        .args(["1", "--model", "gpt-warn-no-prices"])
        .output()
        .expect("model change without prices");
    assert!(
        mod_warn.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_warn.stderr)
    );
    assert!(
        String::from_utf8_lossy(&mod_warn.stdout).contains("pass --prices to reprice"),
        "{}",
        String::from_utf8_lossy(&mod_warn.stdout)
    );

    wait_for("epoch2 logged", || swarm.work(1, "epoch2_logged").exists());
    let mod_prices = swarm
        .command("modify")
        .args([
            "1",
            "--model",
            "gpt-expensive",
            "--prices",
            "10,1,20",
            "--restart",
        ])
        .output()
        .expect("model change with prices");
    assert!(
        mod_prices.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_prices.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&mod_prices.stdout).contains("warning:"),
        "{}",
        String::from_utf8_lossy(&mod_prices.stdout)
    );
    wait_for("third spend recorded", || {
        swarm.status().contains("\nspend\t$12.00 / $50.00\n")
    });

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");
}

#[test]
fn optional_role_briefs_across_mixed_models_snapshots_live_modify_replace_and_continue() {
    let swarm = Swarm::new(&[
        r#"
touch ready
await sh -c 'ls "$1/inbox"/*-modified.md >/dev/null 2>&1' _ "$session"
cat "$session/inbox"/*-modified.md > modified_notice
rm -f "$session/inbox"/*-modified.md
touch saw_modified
idle
"#,
        r#"
touch ready
idle
"#,
        r#"
touch ready
idle
"#,
    ])
    .with("minutes", json!(2.0))
    .with("continue_minutes_min", json!(999.0))
    .with("sandbox", json!("bwrap"));

    let claude_auth_dir = swarm.root.join("claude-role-auth");
    std::fs::create_dir_all(&claude_auth_dir).expect("create claude_auth_dir");
    let claude_auth = claude_auth_dir.join("claude.json");
    std::fs::write(&claude_auth, r#"{"api_key":"sk-ant-api03-test"}"#).expect("write claude auth");

    let live_brief = swarm.brief("live-explorer.md", b"Live attached explorer brief.\n");
    let prover_brief = swarm.brief("prover-part2.md", b"Prover brief for part 2.\n");

    let roles_part1 = json!([
        {
            "name": "explorer",
            "count": 1,
            "model": "gpt-explorer",
            "reasoning_effort": "medium",
            "prices": { "input": 2.0, "cached_input": 0.5, "output": 8.0 },
        },
        {
            "name": "prover",
            "count": 1,
            "brief": null,
            "provider": "anthropic",
            "model": "claude-prover",
            "reasoning_effort": "high",
            "api_base": "http://anthropic.invalid/v1",
            "auth_file": &claude_auth,
            "max_output_tokens": 4096,
            "prices": { "input": 3.0, "cached_input": 0.3, "output": 15.0 },
        },
        {
            "name": "verifier",
            "count": 1,
            "model": "gpt-verifier",
        },
    ]);
    let swarm = swarm.with("roles", roles_part1);

    let mut child = swarm.spawn();
    wait_for("all three brief-less role agents ready", || {
        swarm.work(1, "ready").exists()
            && swarm.work(2, "ready").exists()
            && swarm.work(3, "ready").exists()
            && swarm.run.join("control.sock").exists()
    });

    let task1 = read(&swarm.run.join("agents/1/task.md"));
    let task2 = read(&swarm.run.join("agents/2/task.md"));
    let task3 = read(&swarm.run.join("agents/3/task.md"));
    assert!(!task1.contains("You are agent"), "{task1}");
    assert!(!task1.contains("## Brief"), "{task1}");
    assert!(!task2.contains("You are agent"), "{task2}");
    assert!(!task2.contains("## Brief"), "{task2}");
    assert!(!task3.contains("You are agent"), "{task3}");
    assert!(!task3.contains("## Brief"), "{task3}");

    let cfg1: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/config.json"))).expect("cfg1");
    assert_eq!(cfg1["model"], "gpt-explorer");
    assert_eq!(cfg1["reasoning_effort"], "medium");
    let cfg2: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/2/config.json"))).expect("cfg2");
    assert_eq!(cfg2["provider"], "anthropic");
    assert_eq!(cfg2["model"], "claude-prover");
    assert_eq!(cfg2["max_output_tokens"], 4096);
    let cfg3: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/3/config.json"))).expect("cfg3");
    assert_eq!(cfg3["model"], "gpt-verifier");

    let part1 = swarm.run.join("parts/1");
    assert!(
        !part1.join("briefs").exists(),
        "parts/1/briefs must not exist when all roles omit brief"
    );
    let snap1: Value = serde_json::from_str(&read(&part1.join("snapshot.json"))).expect("snap1");
    let snap_roles1 = snap1["roles_and_agents"].as_array().expect("roles1");
    assert_eq!(snap_roles1.len(), 3);
    assert_eq!(snap_roles1[0]["role"], "explorer");
    assert_eq!(snap_roles1[0]["provider"], "openai-responses");
    assert_eq!(snap_roles1[0]["model"], "gpt-explorer");
    assert!(snap_roles1[0].get("mount_results").is_none());
    assert_eq!(snap_roles1[1]["role"], "prover");
    assert_eq!(snap_roles1[1]["provider"], "anthropic");
    assert_eq!(snap_roles1[1]["model"], "claude-prover");
    assert_eq!(snap_roles1[2]["role"], "verifier");
    assert_eq!(snap_roles1[2]["model"], "gpt-verifier");
    for entry in snap_roles1 {
        assert!(entry.get("brief_snapshot").is_none(), "{entry}");
        assert!(entry.get("runner").is_none(), "{entry}");
    }

    let mod_out = swarm
        .command("modify")
        .args([
            "1",
            "--brief",
            live_brief.to_str().expect("live_brief path"),
        ])
        .output()
        .expect("modify agent 1 brief");
    assert!(
        mod_out.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_out.stderr)
    );
    wait_for("agent 1 observed modified notice", || {
        swarm.work(1, "saw_modified").exists()
    });
    assert!(
        read(&swarm.work(1, "modified_notice")).contains("$SMENOS_SESSION/task.md changed"),
        "{}",
        read(&swarm.work(1, "modified_notice"))
    );
    let task1_modified = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        !task1_modified.contains("You are agent")
            && task1_modified.contains("\n## Brief\n\nLive attached explorer brief.\n"),
        "{task1_modified}"
    );
    assert!(!read(&swarm.run.join("agents/2/task.md")).contains("## Brief"));

    let rep_out = swarm
        .command("replace")
        .arg("3")
        .output()
        .expect("live replace brief-less agent 3");
    assert!(
        rep_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_out.stderr)
    );
    wait_for("replaced agent 3 ready", || swarm.work(3, "ready").exists());
    let task3_replaced = read(&swarm.run.join("agents/3/task.md"));
    assert!(
        !task3_replaced.contains("You are agent") && !task3_replaced.contains("## Brief"),
        "{task3_replaced}"
    );

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let swarm = swarm.with("continue_minutes_min", json!(999.0)).with(
        "roles",
        json!([
            {
                "name": "explorer",
                "count": 1,
                "model": "gpt-explorer",
                "reasoning_effort": "medium",
                "prices": { "input": 2.0, "cached_input": 0.5, "output": 8.0 },
            },
            {
                "name": "prover",
                "count": 1,
                "brief": &prover_brief,
                "provider": "anthropic",
                "model": "claude-prover",
                "reasoning_effort": "high",
                "api_base": "http://anthropic.invalid/v1",
                "auth_file": &claude_auth,
                "max_output_tokens": 4096,
                "prices": { "input": 3.0, "cached_input": 0.3, "output": 15.0 },
            },
            {
                "name": "verifier",
                "count": 1,
                "model": "gpt-verifier",
            },
        ]),
    );
    let script_part2 = format!(
        "{SCRIPT_HEAD}1|2|3)\ncat \"$session/inbox\"/*.md > inbox_part2_body 2>/dev/null || true\nrm -f \"$session/inbox\"/*.md\nexit 0\n;;\nesac\n"
    );
    std::fs::write(swarm.root.join("agent.sh"), script_part2).expect("update agent script");

    swarm.continued("agents_finished");

    let task1_p2 = read(&swarm.run.join("agents/1/task.md"));
    let task2_p2 = read(&swarm.run.join("agents/2/task.md"));
    let task3_p2 = read(&swarm.run.join("agents/3/task.md"));
    assert!(!task1_p2.contains("## Brief"), "{task1_p2}");
    assert!(
        task2_p2.contains("\n## Brief\n\nProver brief for part 2.\n"),
        "{task2_p2}"
    );
    assert!(!task3_p2.contains("## Brief"), "{task3_p2}");

    assert!(
        read(&swarm.work(1, "inbox_part2_body")).contains("$SMENOS_SESSION/task.md changed"),
        "{}",
        read(&swarm.work(1, "inbox_part2_body"))
    );
    assert!(
        read(&swarm.work(2, "inbox_part2_body")).contains("$SMENOS_SESSION/task.md changed"),
        "{}",
        read(&swarm.work(2, "inbox_part2_body"))
    );
    assert_eq!(
        read(&swarm.work(3, "inbox_part2_body")),
        "The run continues.\n"
    );

    let part2 = swarm.run.join("parts/2");
    let snap2: Value = serde_json::from_str(&read(&part2.join("snapshot.json"))).expect("snap2");
    let snap_roles2 = snap2["roles_and_agents"].as_array().expect("roles2");
    assert!(snap_roles2[0].get("brief_snapshot").is_none());
    assert_eq!(snap_roles2[1]["brief_snapshot"], "briefs/prover.md");
    assert!(snap_roles2[2].get("brief_snapshot").is_none());
    assert_eq!(
        read(&part2.join("briefs/prover.md")),
        "Prover brief for part 2.\n"
    );
    let mut briefs_files = Vec::new();
    collect_files_under(&part2.join("briefs"), &mut briefs_files);
    assert_eq!(briefs_files, vec![part2.join("briefs/prover.md")]);

    let drain_out = swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("drain run with optional role briefs");
    assert!(
        drain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    assert!(!swarm.run.join("parts/3/briefs").exists());
    let snap3: Value =
        serde_json::from_str(&read(&swarm.run.join("parts/3/snapshot.json"))).expect("snap3");
    assert_eq!(snap3["mode"], "drain");
    assert_eq!(snap3["roles_and_agents"][0]["role"], "explorer");
    assert_eq!(snap3["roles_and_agents"][1]["role"], "prover");
    assert_eq!(snap3["roles_and_agents"][2]["role"], "verifier");

    swarm.replace(1);
    swarm.continued("agents_finished");
    let task1_p4 = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        !task1_p4.contains("You are agent") && !task1_p4.contains("## Brief"),
        "{task1_p4}"
    );
}

#[test]
fn config_rejects_unknown_runner_role_and_missing_required_native_top_level_keys() {
    for legacy_role in [
        json!({
            "name": "worker",
            "count": 1,
            "brief": "/tmp/brief.md",
            "runner": {
                "program": "/bin/sh",
                "model": "custom-model",
                "state_dir": "/tmp",
                "allow_host_network": true,
            },
        }),
        json!({
            "name": "worker",
            "count": 1,
            "runner": {
                "program": "/bin/sh",
                "model": "custom-model",
                "state_dir": "/tmp",
                "allow_host_network": true,
            },
        }),
    ] {
        let legacy_attempt = Swarm::new(&["exit 1"])
            .with("sandbox", json!("bwrap"))
            .with("roles", json!([legacy_role]));
        let legacy_err = legacy_attempt.refused();
        assert!(
            legacy_err.contains("unknown field `runner`"),
            "expected unknown field `runner`, got: {legacy_err}"
        );
    }

    let auth_overlap = Swarm::new(&["exit 1"]);
    let brief_in_auth = auth_overlap.root.join("auth/secret-brief.md");
    std::fs::write(&brief_in_auth, "secret\n").expect("write brief in auth dir");
    let auth_overlap_err = auth_overlap
        .with(
            "roles",
            json!([{ "name": "worker", "count": 1, "brief": &brief_in_auth }]),
        )
        .refused();
    assert!(
        auth_overlap_err.contains("credential directory"),
        "{auth_overlap_err}"
    );

    let sym_brief_swarm = Swarm::new(&["exit 1"]);
    let real_brief = sym_brief_swarm.brief("real.md", b"real brief\n");
    let link_brief = sym_brief_swarm.root.join("link.md");
    std::os::unix::fs::symlink(&real_brief, &link_brief).expect("symlink brief");
    let sym_brief_err = sym_brief_swarm
        .with(
            "roles",
            json!([{ "name": "worker", "count": 1, "brief": &link_brief }]),
        )
        .refused();
    assert!(sym_brief_err.contains("is a symlink"), "{sym_brief_err}");

    for missing_key in [
        "package",
        "agents",
        "model",
        "minutes",
        "budget_dollars",
        "prices",
    ] {
        let mut swarm = Swarm::new(&["exit 1"]).with(
            "roles",
            json!([{
                "name": "worker",
                "count": 1,
            }]),
        );
        swarm
            .config
            .as_object_mut()
            .expect("config object")
            .remove(missing_key);
        let err = swarm.refused();
        assert!(
            err.contains(&format!("missing field `{missing_key}`")),
            "expected missing field `{missing_key}`, got: {err}"
        );
    }

    let (port, _seen) = spawn_mock_model_server(|_, _| {
        (200, "text/event-stream", openai_sse_message("Defaults ok."))
    });
    let mut defaulted_swarm = Swarm::new(&["exit 1"])
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
        .with("continue_minutes_min", json!(999.0));
    write_valid_openai_auth(&defaulted_swarm);
    for optional_key in [
        "reasoning_effort",
        "agent_program",
        "agent_prompt",
        "bash_timeout_seconds",
        "bash_timeout_seconds_max",
        "bash_output_bytes_max",
        "context_window_tokens",
        "model_call_seconds_max",
        "retries",
        "retry_wait_seconds",
        "refusals_max",
    ] {
        defaulted_swarm
            .config
            .as_object_mut()
            .expect("config object")
            .remove(optional_key);
    }
    defaulted_swarm.ended("agents_finished");
}

#[test]
fn config_rejects_sharing_ledger_and_ledger_seed_before_starting_any_agent() {
    for legacy_sharing in ["ledger", "folder", "none"] {
        let sharing_attempt = Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"])
            .with("sharing", json!(legacy_sharing));
        let sharing_err = sharing_attempt.refused();
        assert!(
            sharing_err.contains("unknown field `sharing`"),
            "expected sharing {legacy_sharing:?} to be rejected, got: {sharing_err}"
        );
        assert!(!sharing_attempt.root.join("agent-ran").exists());
        assert!(!sharing_attempt.run.join("agents").exists());
        assert!(!sharing_attempt.run.join("journal.jsonl").exists());
    }

    for isolated in [false, true] {
        let seed_attempt =
            Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"]).with("isolated", json!(isolated));
        let seed_dir = seed_attempt.root.join("seed");
        std::fs::create_dir_all(&seed_dir).expect("create seed dir");
        for seed_val in [json!(&seed_dir), Value::Null, json!("relative-seed")] {
            let attempt = Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"])
                .with("isolated", json!(isolated))
                .with("ledger_seed", seed_val);
            let err = attempt.refused();
            assert!(
                err.contains("unknown field `ledger_seed`"),
                "expected unknown field `ledger_seed` under isolated={isolated}, got: {err}"
            );
            assert!(!attempt.root.join("agent-ran").exists());
            assert!(!attempt.run.join("agents").exists());
            assert!(!attempt.run.join("journal.jsonl").exists());
        }
    }

    let valid_swarm = Swarm::new(&["exit 1"]);
    valid_swarm.ended("agents_ended");
    let agent1_cfg: Value =
        serde_json::from_str(&read(&valid_swarm.run.join("agents/1/config.json")))
            .expect("agent 1 config");
    assert!(
        agent1_cfg.get("ledger_seed").is_none(),
        "ledger_seed must never appear in agent config: {agent1_cfg}"
    );
    let seed_path = valid_swarm.root.join("seed");
    let cont_with_seed = valid_swarm.with("ledger_seed", json!(seed_path));
    let cont_err = cont_with_seed.refuses("continue", &[]);
    assert!(
        cont_err.contains("unknown field `ledger_seed`"),
        "expected continue to reject `ledger_seed`, got: {cont_err}"
    );
    let agent1_cfg_after: Value =
        serde_json::from_str(&read(&cont_with_seed.run.join("agents/1/config.json")))
            .expect("agent 1 config after refused continue");
    assert!(agent1_cfg_after.get("ledger_seed").is_none());

    let ledger_cli = swarm_command()
        .args(["ledger", "status"])
        .output()
        .expect("invoke removed swarm ledger subcommand");
    assert_eq!(ledger_cli.status.code(), Some(2));
    assert!(
        !String::from_utf8_lossy(&ledger_cli.stderr).contains("swarm ledger"),
        "usage must not advertise swarm ledger: {}",
        String::from_utf8_lossy(&ledger_cli.stderr)
    );
}

#[test]
fn two_role_run_with_custom_falsifier_brief_withdraws_flawed_constructor_record() {
    let stances_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("stances");
    assert!(
        !stances_dir.exists(),
        "built-in stances directory must not exist: {}",
        stances_dir.display()
    );

    let challenge_judge = r#"
set -eu
mode=$(sed -n '1p' submission.txt)
case "$mode" in
  construct)
    claim=$(sed -n '2p' submission.txt)
    echo "{\"valid\":true,\"measure\":$claim,\"notes\":\"accepted candidate construction\"}"
    ;;
  challenge)
    target=$(sed -n '2p' submission.txt)
    witness=$(sed -n '3p' submission.txt)
    if [ -f "/results/1/$target/submission.txt" ] \
        && grep -q "flawed-reduction" "/results/1/$target/submission.txt" \
        && [ "$witness" = "counterexample:x=0" ]; then
      echo "{\"valid\":false,\"failure_reason\":\"scientific\",\"notes\":\"falsified result $target with $witness\",\"withdraws\":[$target]}"
    else
      echo '{"valid":false,"notes":"challenge did not falsify target"}'
    fi
    ;;
  *)
    echo '{"valid":false,"failure_reason":"invalid_submission","notes":"unknown mode"}'
    ;;
esac
"#;

    let falsifier_text =
        "Custom falsifier brief: submit concrete counterexamples to withdraw unsound records.\n";
    let swarm = Swarm::new(&[
        r#"
printf 'construct\n42\nflawed-reduction\n' > submission.txt
n=$(submit submission.txt)
await judged "$n"
w() { ls "$session"/inbox/*-withdrawn-1.md >/dev/null 2>&1; }
await w
cat "$session"/inbox/*-withdrawn-1.md > withdrawn_notice
exit 1
"#,
        r#"
r1_valid() { test -f "$SMENOS_RUN/record/record.json"; }
await r1_valid
test ! -e "$SMENOS_RUN/results" || exit 4
grep -q 'flawed-reduction' "$SMENOS_RUN/record/submission.txt" || exit 3
target=$(python3 -c 'import json, os; print(json.load(open(os.environ["SMENOS_RUN"] + "/record/record.json"))["id"])')
printf 'challenge\n%s\ncounterexample:x=0\n' "$target" > submission.txt
c=$(submit submission.txt)
until results | grep -q "^$c	"; do sleep 0.02; done
results > after_challenge
exit 1
"#,
    ])
    .judge_json(json!({
        "command": challenge_judge,
        "sandbox": "bwrap",
        "mount_results": true,
        "objective": {"kind": "single-direction", "direction": "higher"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }))
    .with("sandbox", json!("bwrap"));
    let falsifier_brief = swarm.brief("falsifier.md", falsifier_text.as_bytes());
    let swarm = swarm.with(
        "roles",
        json!([
            { "name": "constructor", "count": 1 },
            { "name": "falsifier", "count": 1, "brief": falsifier_brief },
        ]),
    );

    swarm.ended("agents_ended");

    let task1 = read(&swarm.run.join("agents/1/task.md"));
    assert!(!task1.contains("## Brief"), "{task1}");
    let task2 = read(&swarm.run.join("agents/2/task.md"));
    assert!(!task2.contains("You are agent"), "{task2}");
    assert!(task2.contains(falsifier_text.trim()), "{task2}");
    assert!(!task2.contains("## Ledger"), "{task2}");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "withdrawn", "{r1}");
    assert_eq!(r1["withdrawn_by"], 2, "{r1}");
    assert!(r1.get("uses").is_none(), "{r1}");

    let r2 = swarm.result("2", 2);
    assert_eq!(r2["verdict"], "invalid", "{r2}");
    assert_eq!(r2["failure_reason"], "scientific", "{r2}");
    assert!(
        r2["notes"]
            .as_str()
            .expect("r2 notes")
            .contains("falsified result 1"),
        "{r2}"
    );

    assert_eq!(
        read(&swarm.work(1, "withdrawn_notice")),
        "Submission 1 was withdrawn.\n"
    );
    assert!(
        std::fs::read_dir(swarm.run.join("record"))
            .expect("read record dir")
            .next()
            .is_none(),
        "record/ must be empty after flawed record is withdrawn"
    );
    let after_challenge = read(&swarm.work(2, "after_challenge"));
    assert_eq!(
        after_challenge,
        "number\tverdict\tmeasure\trecord\tnotes\n1\tinvalid (scientific)\t-\t-\t\"falsified result 1 with counterexample:x=0\"\n",
        "{after_challenge}"
    );
    let status = swarm.status();
    assert!(status.contains("\nrecord\tnone\n"), "{status}");
    assert!(!status.contains("\nledger\t"), "{status}");
}

#[test]
fn judge_rejects_verify_field_and_runs_preflight_parallel_command_recheck_and_withdraws() {
    let rejected = Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"]).judge_json(json!({
        "verify": {
            "command": "true",
            "sandbox": "bwrap",
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        },
        "command": "echo '{\"valid\":true,\"measure\":1}'",
        "sandbox": "bwrap",
        "objective": {"kind": "single-direction", "direction": "higher"},
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    }));
    let verify_err = rejected.refused();
    assert!(
        verify_err.contains("unknown field `verify`"),
        "expected judge.json verify key to be rejected, got: {verify_err}"
    );
    assert!(!rejected.root.join("agent-ran").exists());
    assert!(!rejected.run.join("journal.jsonl").exists());

    let preflight_cmd = r#"set -eu
test "${SMENOS_PREFLIGHT:-}" = "1"
test -z "${SMENOS_VERIFY_STDOUT:-}"
test -z "${SMENOS_VERIFY_STDERR:-}"
mode=$(sed -n '1p' answer)
if [ "$mode" = "bad-pre" ]; then
  echo '{"valid":false,"notes":"rejected in preflight"}'
  exit 1
fi
"#;

    let judge_cmd = r#"set -eu
test -z "${SMENOS_PREFLIGHT:-}"
test -z "${SMENOS_VERIFY_STDOUT:-}"
test -z "${SMENOS_VERIFY_STDERR:-}"
mode=$(sed -n '1p' answer)
val=$(sed -n '2p' answer)
touch started
if [ "$mode" = "hold" ]; then
  until [ -e /package/open-sub-2 ]; do sleep 0.02; done
  echo "{\"valid\":true,\"measure\":$val,\"notes\":\"held-$SMENOS_SUBMISSION\"}"
else
  echo "{\"valid\":true,\"measure\":$val,\"notes\":\"prelim-$SMENOS_SUBMISSION\"}"
fi
"#;

    let recheck_cmd = r#"python3 - <<'PY'
import json, os

assert "SMENOS_VERIFY_STDOUT" not in os.environ
assert "SMENOS_VERIFY_STDERR" not in os.environ
assert "SMENOS_PREFLIGHT" not in os.environ

with open(os.environ["SMENOS_JUDGMENT"]) as fh:
    judgment = json.load(fh)
with open(os.environ["SMENOS_COMMIT_DELTA"]) as fh:
    delta = json.load(fh)

committed = [entry["number"] for entry in delta["committed"]]
assert committed == [2], f"expected [2] in commit delta, got {committed}"
r2_file = os.path.join(os.environ["SMENOS_RESULTS"], "1", "2", "answer")
assert os.path.isfile(r2_file), f"expected {r2_file} mounted read-only"
judgment["withdraws"] = [2]
judgment["notes"] = "rechecked-and-withdrew-2"
print(json.dumps(judgment))
PY"#;

    let swarm = Swarm::new(&[r#"
printf 'bad-pre\n0\n' > answer
submit answer > /dev/null
await judged 1
printf 'hold\n10\n' > answer
submit answer > /dev/null
printf 'supersede\n25\n' > answer
submit answer > /dev/null
await judged 3
exit 1
"#])
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(2))
    .with("max_pending_per_agent", json!(2))
    .judge_json(json!({
        "command": judge_cmd,
        "sandbox": "bwrap",
        "mount_results": true,
        "objective": {"kind": "single-direction", "direction": "higher"},
        "time_limit_seconds": 30,
        "memory_bytes": 134217728,
        "preflight": {
            "command": preflight_cmd,
            "time_limit_seconds": 15,
            "memory_bytes": 67108864,
        },
        "recheck": {
            "command": recheck_cmd,
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
    }));

    let child = swarm.spawn();
    wait_for(
        "sub 1 failed preflight, sub 2 held in judge, sub 3 buffered in ready",
        || {
            swarm.run.join("results/1/1.json").exists()
                && swarm.run.join("judge/2/work/started").exists()
                && swarm.run.join("judge/3").is_dir()
                && !swarm.run.join("judge/3/work").exists()
        },
    );
    std::fs::write(swarm.package.join("open-sub-2"), "").expect("open sub 2");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "invalid", "{r1}");
    assert_eq!(r1["failure_reason"], "preflight", "{r1}");
    assert_eq!(r1["notes"], "rejected in preflight", "{r1}");

    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "withdrawn", "{r2}");
    assert_eq!(r2["withdrawn_by"], 3, "{r2}");

    let r3 = swarm.result("1", 3);
    assert_eq!(r3["verdict"], "valid", "{r3}");
    assert_eq!(r3["measure"], 25.0, "{r3}");
    assert_eq!(r3["notes"], "rechecked-and-withdrew-2", "{r3}");

    let rechecks = swarm.events_named("recheck");
    assert_eq!(rechecks.len(), 1, "{rechecks:?}");
    assert_eq!(rechecks[0]["number"], 3);
    assert_eq!(read(&swarm.run.join("record/answer")), "supersede\n25\n");
    assert_judge_dir_empty(&swarm);
}

#[test]
fn swarm_replace_live_and_offline_purges_session_readonly_files_without_replaced_dir_and_freezes_spend()
 {
    let swarm = Swarm::new(&[
        r#"
if [ ! -e "$PACKAGE/part1-live-replaced" ]; then
  echo "readonly-v1" > readonly.txt
  chmod 0400 readonly.txt
  mkdir -p ro_dir/nested
  echo "locked-v1" > ro_dir/nested/locked.txt
  chmod 0400 ro_dir/nested/locked.txt
  chmod 0500 ro_dir/nested ro_dir
  echo 12 > answer
  n=$(submit answer)
  until results | grep -q "^$n	"; do sleep 0.02; done
  echo '{"trace":"session-1"}'
  printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":500000,"output_tokens":250000}\n' "$(date +%s)" >> "$session/journal.jsonl"
  touch a1-session1-ready
  idle
elif [ ! -e "$PACKAGE/part2-after-offline-replace" ]; then
  if [ -e readonly.txt ] || [ -e ro_dir ]; then
    echo "LEAKED-V1" > leaked
    exit 9
  fi
  cat "$session"/inbox/*.md > a1-live-inbox 2>/dev/null || true
  echo "readonly-v2" > readonly_v2.txt
  chmod 0400 readonly_v2.txt
  mkdir -p ro_dir_v2/sub
  echo "locked-v2" > ro_dir_v2/sub/file.txt
  chmod 0400 ro_dir_v2/sub/file.txt
  chmod 0000 ro_dir_v2/sub ro_dir_v2
  echo '{"trace":"session-2"}'
  printf '{"event":"model","at":%s,"input_tokens":500000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
  touch a1-session2-ready
  idle
else
  if [ -e readonly.txt ] || [ -e readonly_v2.txt ] || [ -e ro_dir ] || [ -e ro_dir_v2 ]; then
    echo "LEAKED-V2" > leaked
    exit 9
  fi
  echo '{"trace":"session-3"}'
  printf '{"event":"model","at":%s,"input_tokens":100000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
  exit 1
fi
"#,
        r#"
if [ -e "$PACKAGE/part2-after-offline-replace" ]; then
  exit 1
fi
touch a2-ready
idle
"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with("model", json!("model-v1"))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(50.0))
    .with(
        "prices",
        json!({"input": 2.0, "cached_input": 0.5, "output": 4.0}),
    );

    let mut child = swarm.spawn();
    wait_for("agent 1 session 1 and agent 2 ready", || {
        swarm.work(1, "a1-session1-ready").exists()
            && swarm.work(2, "a2-ready").exists()
            && swarm.run.join("control.sock").exists()
    });
    std::fs::write(swarm.package.join("part1-live-replaced"), "").expect("mark live replaced");

    let live_out = swarm
        .command("replace")
        .args([
            "1",
            "--model",
            "model-v2",
            "--prices",
            "10,5,20",
            "--message",
            "fresh live session",
        ])
        .output()
        .expect("run live replace");
    assert!(
        live_out.status.success(),
        "{}",
        String::from_utf8_lossy(&live_out.stderr)
    );
    let live_stdout = String::from_utf8_lossy(&live_out.stdout);
    assert!(
        live_stdout.contains("replaced agent 1 live") && !live_stdout.contains("replaced/"),
        "{live_stdout}"
    );

    wait_for("agent 1 session 2 ready", || {
        swarm.work(1, "a1-session2-ready").exists()
    });
    assert!(!swarm.work(1, "leaked").exists());
    assert!(
        !swarm.run.join("replaced").exists(),
        "live replace must not create replaced/ directory"
    );
    assert!(
        read(&swarm.work(1, "a1-live-inbox")).contains("fresh live session"),
        "{}",
        read(&swarm.work(1, "a1-live-inbox"))
    );
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(read(&swarm.run.join("results/1/1/answer")), "12\n");
    let trace_after_live = read(&swarm.run.join("traces/1.jsonl"));
    assert!(
        trace_after_live.contains(r#"{"trace":"session-1"}"#)
            && trace_after_live.contains(r#"{"trace":"session-2"}"#),
        "{trace_after_live}"
    );

    let replaced_after_live = swarm.events_named("agent_replaced");
    assert_eq!(replaced_after_live.len(), 1);
    assert_eq!(replaced_after_live[0]["agent"], 1);
    assert_eq!(replaced_after_live[0]["live"], true);
    assert!(
        replaced_after_live[0].get("session").is_none(),
        "agent_replaced must omit session field: {}",
        replaced_after_live[0]
    );
    assert_eq!(replaced_after_live[0]["model"], "model-v1");
    assert_eq!(
        replaced_after_live[0]["prices"],
        json!({"input": 2.0, "cached_input": 0.5, "output": 4.0})
    );
    assert_eq!(replaced_after_live[0]["input_tokens"], 1_000_000);
    assert_eq!(replaced_after_live[0]["cached_input_tokens"], 500_000);
    assert_eq!(replaced_after_live[0]["output_tokens"], 250_000);
    assert_eq!(replaced_after_live[0]["dollars"], 2.25);

    wait_for("live status reflects frozen + live session spend", || {
        swarm.status().contains("\nspend\t$7.25 / $50.00\n")
    });

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let swarm = swarm.with("model", json!("model-v3")).with(
        "prices",
        json!({"input": 100.0, "cached_input": 50.0, "output": 200.0}),
    );
    swarm.config_write();

    let offline_stdout = swarm.replace(1);
    assert!(
        !offline_stdout.contains("replaced/"),
        "offline replace output must not reference replaced/: {offline_stdout}"
    );
    assert!(
        !swarm.run.join("agents/1").exists(),
        "offline replace must completely delete agents/1 in place"
    );
    assert!(
        !swarm.run.join("replaced").exists(),
        "offline replace must never create replaced/ directory"
    );
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(read(&swarm.run.join("results/1/1/answer")), "12\n");
    assert!(swarm.run.join("traces/1.jsonl").is_file());

    let replaced_events = swarm.events_named("agent_replaced");
    assert_eq!(replaced_events.len(), 2);
    assert!(
        replaced_events[1].get("session").is_none(),
        "offline agent_replaced must omit session field: {}",
        replaced_events[1]
    );
    assert_eq!(replaced_events[1]["model"], "model-v2");
    assert_eq!(
        replaced_events[1]["prices"],
        json!({"input": 10.0, "cached_input": 5.0, "output": 20.0})
    );
    assert_eq!(replaced_events[1]["input_tokens"], 500_000);
    assert_eq!(replaced_events[1]["dollars"], 5.0);

    let status_after_offline = swarm.status();
    assert!(
        status_after_offline.contains("\nspend\t$7.25 / $50.00\n"),
        "{status_after_offline}"
    );

    std::fs::write(swarm.package.join("part2-after-offline-replace"), "").expect("mark part 2");
    swarm.continued("agents_ended");
    assert!(!swarm.work(1, "leaked").exists());
    assert!(!swarm.run.join("replaced").exists());
    assert_eq!(swarm.last_end()["spend_dollars"], 17.25);
    let status_after_continue = swarm.status();
    assert!(
        status_after_continue.contains("\nspend\t$17.25 / $50.00\n"),
        "{status_after_continue}"
    );
    let trace_final = read(&swarm.run.join("traces/1.jsonl"));
    assert!(
        trace_final.contains(r#"{"trace":"session-1"}"#)
            && trace_final.contains(r#"{"trace":"session-2"}"#)
            && trace_final.contains(r#"{"trace":"session-3"}"#),
        "{trace_final}"
    );

    let valid_journal = read(&swarm.run.join("journal.jsonl"));
    std::fs::write(
        swarm.run.join("journal.jsonl"),
        format!(
            "{}\n",
            json!({
                "event": "start",
                "at": 1000,
                "agents": 2,
                "isolated": false,
                "sandbox": "bwrap",
            })
        ),
    )
    .expect("write start without agent_epochs");
    let missing_epochs_err = swarm.refuses("status", &[]);
    assert!(
        missing_epochs_err.contains("agent_epochs"),
        "expected start without agent_epochs to be rejected, got: {missing_epochs_err}"
    );

    std::fs::write(
        swarm.run.join("journal.jsonl"),
        format!(
            "{valid_journal}{}\n",
            json!({
                "event": "agent_replaced",
                "at": 9999999999_u64,
                "agent": 1,
            })
        ),
    )
    .expect("write agent_replaced without dollars");
    let missing_dollars_err = swarm.refuses("status", &[]);
    assert!(
        missing_dollars_err.contains("dollars"),
        "expected agent_replaced without dollars to be rejected, got: {missing_dollars_err}"
    );
    std::fs::write(swarm.run.join("journal.jsonl"), valid_journal).expect("restore journal");
}

#[test]
fn tagged_objective_validation_and_legacy_config_rejection() {
    for legacy_judge in [
        json!({
            "command": JUDGE,
            "direction": "lower",
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "metrics": { "a": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "collection": true,
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": JUDGE,
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": JUDGE,
            "objective": { "kind": "unknown-kind" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": JUDGE,
            "objective": { "kind": "single-direction", "direction": "lower", "min_delta": -0.1 },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": JUDGE,
            "objective": { "kind": "single-direction", "direction": "lower", "extra": 1 },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": { "kind": "pareto-frontier", "metrics": {} },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": {
                "kind": "pareto-frontier",
                "metrics": { "a": "lower" },
                "epsilon": { "unknown": 0.1 }
            },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": {
                "kind": "pareto-frontier",
                "metrics": { "a": "lower" },
                "epsilon": { "a": -0.01 }
            },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": {
                "kind": "pareto-frontier",
                "metrics": { "a": "lower" },
                "max_entries": 0
            },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": { "kind": "catalog", "extra": true },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
    ] {
        let attempt = Swarm::new(&["touch \"$ROOT/ran\"\nexit 1"]).judge_json(legacy_judge.clone());
        let err = attempt.refused();
        assert!(
            !err.is_empty(),
            "expected invalid judge.json {legacy_judge} to be refused"
        );
        assert!(!attempt.root.join("ran").exists());
        assert!(!attempt.run.join("journal.jsonl").exists());
    }

    let valid_judge = json!({
        "command": JUDGE,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    });
    for (bad_key, bad_val, expected) in [
        ("sharing", json!("folder"), "unknown field `sharing`"),
        ("sharing", json!("none"), "unknown field `sharing`"),
        ("record_news", json!(false), "unknown field `record_news`"),
        ("record_news", json!(true), "unknown field `record_news`"),
        (
            "roles",
            json!([{ "name": "worker", "count": 1, "mount_results": false }]),
            "unknown field `mount_results`",
        ),
        (
            "max_pending_per_agent",
            json!(0),
            "max_pending_per_agent is 0",
        ),
        ("end_warning_minutes", json!(1.0), "end_warning_minutes"),
    ] {
        let attempt = Swarm::new(&["touch \"$ROOT/ran\"\nexit 1"])
            .judge_json(valid_judge.clone())
            .with("minutes", json!(1.0))
            .with(bad_key, bad_val);
        let err = attempt.refused();
        assert!(
            err.contains(expected),
            "expected {expected:?} for {bad_key}, got: {err}"
        );
        assert!(!attempt.root.join("ran").exists());
    }

    let ok = Swarm::new(&["exit 1"]).judge_json(valid_judge);
    ok.ended("agents_ended");
    let start_events = ok.events_named("start");
    assert_eq!(start_events.len(), 1);
    assert_eq!(start_events[0]["isolated"], false);
    assert!(start_events[0].get("sharing").is_none());

    for subcmd in ["replace", "modify"] {
        let mount_flag_err = ok.refuses(subcmd, &["1", "--mount-results", "false"]);
        assert!(
            mount_flag_err.contains("unknown flag \"--mount-results\""),
            "{mount_flag_err}"
        );
    }
    let results_extra = swarm_command()
        .args(["results", "extra"])
        .output()
        .expect("run results with extra arg");
    assert_eq!(results_extra.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&results_extra.stderr).contains("unexpected argument \"extra\""),
        "{}",
        String::from_utf8_lossy(&results_extra.stderr)
    );
}

#[test]
fn single_direction_min_delta_hysteresis_baton_metadata_and_record_json_filename_rejection() {
    let seed_collision = Swarm::new(&["exit 1"]).judge_json(json!({
        "command": JUDGE,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    std::fs::create_dir_all(seed_collision.package.join("record")).expect("create package record");
    std::fs::write(seed_collision.package.join("record/record.json"), "9\n")
        .expect("write colliding seed record.json");
    let seed_err = seed_collision.refused();
    assert!(seed_err.contains("record.json"), "{seed_err}");

    let swarm = Swarm::new(&[r#"
for val in 8.5 8.0 7.9 6.0 5.5; do
    echo "$val" > answer
    n=$(submit answer)
    await judged "$n"
done
echo 1.0 > record.json
bad_raw=$(submit record.json)
await judged "$bad_raw"
echo 1.0 > answer
submit --replaces 1 record.json > rep_out 2> rep_err
echo $? > rep_code
results > listing
exit 1
"#])
    .starting_record("10.0\n")
    .judge_json(json!({
        "command": JUDGE,
        "objective": { "kind": "single-direction", "direction": "lower", "min_delta": 2.0 },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    swarm.ended("agents_ended");

    let record_events: Vec<u64> = swarm
        .events_named("record")
        .iter()
        .map(|e| e["number"].as_u64().expect("record number"))
        .collect();
    assert_eq!(record_events, [0, 3, 5]);

    let baton_meta: Value =
        serde_json::from_str(&read(&swarm.run.join("record/record.json"))).expect("record.json");
    assert_eq!(baton_meta, json!({ "id": 5, "measure": 5.5 }));
    assert_eq!(read(&swarm.run.join("record/answer")), "5.5\n");

    let r6 = swarm.result("1", 6);
    assert_eq!(r6["verdict"], "invalid", "{r6}");
    assert_eq!(r6["failure_reason"], "invalid_submission", "{r6}");
    assert!(
        r6["notes"]
            .as_str()
            .expect("r6 notes")
            .contains("record.json"),
        "{r6}"
    );
    assert_eq!(read(&swarm.work(1, "rep_code")), "1\n");
    assert!(read(&swarm.work(1, "rep_err")).contains("record.json"));
}

#[test]
fn pareto_frontier_epsilon_dominance_and_crowding_thinning_syncs_frontier_baton() {
    let swarm = Swarm::new(&[r#"
cp "$SMENOS_RUN/frontier/frontier.json" initial_frontier.json
submit_point() {
    printf '%s\n' "$1" > answer
    n=$(submit answer)
    await judged "$n"
}
submit_point '{"valid":true,"metrics":{"loss":10.0,"speed":10.0},"notes":"SECRET_NOTE_1"}'
submit_point '{"valid":true,"metrics":{"loss":9.6,"speed":10.9},"notes":"SECRET_NOTE_2"}'
submit_point '{"valid":true,"metrics":{"loss":1.0,"speed":1.0},"notes":"SECRET_NOTE_3"}'
submit_point '{"valid":true,"metrics":{"loss":20.0,"speed":100.0},"notes":"SECRET_NOTE_4"}'
submit_point '{"valid":true,"metrics":{"loss":9.0,"speed":12.0},"notes":"SECRET_NOTE_5"}'
cp "$SMENOS_RUN/frontier/frontier.json" before_thin_frontier.json
ls "$SMENOS_RUN/frontier" | sort > before_thin_entries
submit_point '{"valid":true,"metrics":{"loss":8.2,"speed":14.0},"notes":"SECRET_NOTE_6"}'
cp "$SMENOS_RUN/frontier/frontier.json" final_frontier.json
ls "$SMENOS_RUN/frontier" | sort > final_entries
results > listing
exit 1
"#])
    .with("sandbox", json!("bwrap"))
    .judge_json(json!({
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "pareto-frontier",
            "metrics": { "loss": "lower", "speed": "higher" },
            "epsilon": { "loss": 0.5, "speed": 1.0 },
            "max_entries": 3
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    swarm.ended("agents_ended");

    let initial: Value =
        serde_json::from_str(&read(&swarm.work(1, "initial_frontier.json"))).expect("initial");
    assert_eq!(initial, json!([]));

    let before_thin: Value =
        serde_json::from_str(&read(&swarm.work(1, "before_thin_frontier.json")))
            .expect("before_thin");
    assert_eq!(
        before_thin,
        json!([
            { "id": 3, "metrics": { "loss": 1.0, "speed": 1.0 } },
            { "id": 4, "metrics": { "loss": 20.0, "speed": 100.0 } },
            { "id": 5, "metrics": { "loss": 9.0, "speed": 12.0 } },
        ])
    );
    assert_eq!(
        read(&swarm.work(1, "before_thin_entries")),
        "3\n4\n5\nfrontier.json\n"
    );

    let final_raw = read(&swarm.run.join("frontier/frontier.json"));
    assert!(
        !final_raw.contains("SECRET_NOTE") && !final_raw.contains("notes"),
        "{final_raw}"
    );
    let final_frontier: Value = serde_json::from_str(&final_raw).expect("final_frontier");
    assert_eq!(
        final_frontier,
        json!([
            { "id": 3, "metrics": { "loss": 1.0, "speed": 1.0 } },
            { "id": 4, "metrics": { "loss": 20.0, "speed": 100.0 } },
            { "id": 6, "metrics": { "loss": 8.2, "speed": 14.0 } },
        ])
    );
    assert_eq!(
        read(&swarm.work(1, "final_entries")),
        "3\n4\n6\nfrontier.json\n"
    );
    assert!(swarm.run.join("frontier/6/answer").is_file());
    assert!(!swarm.run.join("frontier/1").exists());
    assert!(!swarm.run.join("frontier/2").exists());
    assert!(!swarm.run.join("frontier/5").exists());

    let cap_one = Swarm::new(&[r#"
printf '%s\n' '{"valid":true,"metrics":{"loss":1.0,"speed":10.0},"notes":"first"}' > answer
n1=$(submit answer)
await judged "$n1"
printf '%s\n' '{"valid":true,"metrics":{"loss":10.0,"speed":100.0},"notes":"second"}' > answer
n2=$(submit answer)
await judged "$n2"
exit 1
"#])
    .judge_json(json!({
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "pareto-frontier",
            "metrics": { "loss": "lower", "speed": "higher" },
            "max_entries": 1
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    cap_one.ended("agents_ended");
    let cap_one_frontier: Value =
        serde_json::from_str(&read(&cap_one.run.join("frontier/frontier.json")))
            .expect("cap_one frontier.json");
    assert_eq!(
        cap_one_frontier,
        json!([{ "id": 1, "metrics": { "loss": 1.0, "speed": 10.0 } }])
    );
    assert!(cap_one.run.join("frontier/1/answer").is_file());
    assert!(!cap_one.run.join("frontier/2").exists());
}

#[test]
fn bwrap_sandbox_and_cognitive_hygiene_across_batons_and_isolated_mode() {
    let catalog_swarm = Swarm::new(&[
        r#"
ls "$SMENOS_RUN" | sort > seen_run
test ! -e "$SMENOS_RUN/config.json" || echo "LEAK_CONFIG" >> leaks
test ! -e "$SMENOS_RUN/results" || echo "LEAK_RESULTS" >> leaks
test ! -e "$SMENOS_RUN/results-meta" || echo "LEAK_META" >> leaks
test ! -e "$SMENOS_RUN/shared" || echo "LEAK_SHARED" >> leaks
if touch "$SMENOS_RUN/catalog/ro_probe" 2>/dev/null; then
    echo "WRITABLE_BATON" >> leaks
fi
cp "$SMENOS_RUN/catalog/catalog.json" initial_catalog.json
printf '%s\n' '{"valid":true,"dedup_key":"bug/alpha","tags":{"severity":"high"},"notes":"JUDGE_PROSE_SECRET_ALPHA"}' > poc.txt
n1=$(submit poc.txt)
await judged "$n1"
printf '%s\n' '{"valid":true,"dedup_key":"bug/beta","notes":"JUDGE_PROSE_SECRET_BETA"}' > poc.txt
n2=$(submit poc.txt)
await judged "$n2"
cat "$session"/inbox/*-result-1.md > inbox1
results > listing
exit 1
"#,
        r#"
has_two() { [ "$(ls "$SMENOS_RUN/catalog" | wc -l)" -eq 3 ]; }
await has_two
cp "$SMENOS_RUN/catalog/catalog.json" peer_catalog.json
results > peer_listing
exit 1
"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with(
        "roles",
        json!([
            { "name": "auditor", "count": 1 },
            { "name": "reviewer", "count": 1 },
        ]),
    )
    .judge_json(json!({
        "command": "cat poc.txt",
        "objective": { "kind": "catalog" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    catalog_swarm.ended("agents_ended");

    assert!(!catalog_swarm.work(1, "leaks").exists());
    assert_eq!(
        read(&catalog_swarm.work(1, "seen_run")),
        "agents\nbin\ncatalog\nsubmit\n"
    );
    let task1 = read(&catalog_swarm.run.join("agents/1/task.md"));
    assert!(!task1.contains("You are agent"), "{task1}");
    assert!(!task1.contains("role:"), "{task1}");
    assert!(
        task1.contains("The current catalog of accepted findings (catalog.json) and entry directories (<id>/) are read-only in"),
        "{task1}"
    );
    let cat_raw = read(&catalog_swarm.run.join("catalog/catalog.json"));
    assert!(
        !cat_raw.contains("JUDGE_PROSE_SECRET") && !cat_raw.contains("notes"),
        "{cat_raw}"
    );
    let cat_json: Value = serde_json::from_str(&cat_raw).expect("catalog.json");
    assert_eq!(
        cat_json,
        json!([
            { "id": 1, "dedup_key": "bug/alpha", "tags": { "severity": "high" } },
            { "id": 2, "dedup_key": "bug/beta" },
        ])
    );
    assert!(catalog_swarm.run.join("catalog/1/poc.txt").is_file());
    assert!(catalog_swarm.run.join("catalog/2/poc.txt").is_file());
    assert_eq!(catalog_swarm.events_named("catalog").len(), 2);
    assert!(catalog_swarm.events_named("collection").is_empty());

    let inbox1 = read(&catalog_swarm.work(1, "inbox1"));
    assert!(inbox1.contains("JUDGE_PROSE_SECRET_ALPHA"), "{inbox1}");
    let listing1 = read(&catalog_swarm.work(1, "listing"));
    assert_eq!(
        listing1,
        "number\tverdict\tdedup_key\ttags\tnotes\n\
         2\tvalid\tbug/beta\t-\t\"JUDGE_PROSE_SECRET_BETA\"\n\
         1\tvalid\tbug/alpha\tseverity=high\t\"JUDGE_PROSE_SECRET_ALPHA\"\n"
    );
    let peer_listing = read(&catalog_swarm.work(2, "peer_listing"));
    assert_eq!(peer_listing, "number\tverdict\tdedup_key\ttags\tnotes\n");

    let isolated_swarm = Swarm::new(&[r#"
ls "$SMENOS_RUN" | sort > seen_run
echo 4 > answer
n=$(submit answer)
await judged "$n"
exit 1
"#])
    .with("sandbox", json!("bwrap"))
    .with("isolated", json!(true))
    .judge_json(json!({
        "command": JUDGE,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    isolated_swarm.ended("agents_ended");
    assert_eq!(
        read(&isolated_swarm.work(1, "seen_run")),
        "agents\nbin\nsubmit\n"
    );
    let iso_task = read(&isolated_swarm.run.join("agents/1/task.md"));
    assert!(!iso_task.contains("read-only in"), "{iso_task}");
    let host_rec: Value =
        serde_json::from_str(&read(&isolated_swarm.run.join("record/record.json")))
            .expect("host record.json");
    assert_eq!(host_rec, json!({ "id": 1, "measure": 4.0 }));

    let flip_err = isolated_swarm
        .with("isolated", json!(false))
        .refuses("continue", &[]);
    assert!(flip_err.contains("isolated"), "{flip_err}");
}

#[test]
fn leg_scoped_auto_replace_and_cross_reset_inflight_isolation() {
    let auto_swarm = Swarm::new(&[r#"
echo "hold g1 10" > answer
submit answer >> nums
await test -e "$PACKAGE/started-g1"
echo 8 > answer
submit answer >> nums
echo 6 > answer
submit answer >> nums
echo 2 > answer
submit answer >> nums
touch ready_release
await judged 4
results > listing
exit 1
"#])
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(1))
    .judge_json(json!({
        "command": JUDGE,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    let auto_child = auto_swarm.spawn();
    wait_for("agent queued rapid drafts", || {
        auto_swarm.work(1, "ready_release").exists()
    });
    std::fs::write(auto_swarm.package.join("open-g1"), "").expect("release g1");
    finished(auto_child);
    assert_eq!(auto_swarm.end()["reason"], "agents_ended");
    assert_eq!(read(&auto_swarm.work(1, "nums")), "1\n2\n3\n4\n");
    assert_eq!(auto_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(auto_swarm.result("1", 2)["verdict"], "retracted");
    assert_eq!(auto_swarm.result("1", 2)["replaced_by"], 3);
    assert_eq!(auto_swarm.result("1", 3)["verdict"], "retracted");
    assert_eq!(auto_swarm.result("1", 3)["replaced_by"], 4);
    assert_eq!(auto_swarm.result("1", 4)["verdict"], "valid");
    assert_eq!(auto_swarm.result("1", 4)["measure"], 2.0);

    let reset_judge = r#"
n=$(cat answer)
case "$n" in
    hold\ *)
        set -f
        set -- $n
        touch "$PACKAGE/started-$2"
        until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done
        echo "{\"valid\":true,\"measure\":$3,\"notes\":\"LEG1_SECRET_NOTES\"}"
        ;;
    refute\ *)
        set -f
        set -- $n
        echo "{\"valid\":false,\"notes\":\"refuted\",\"withdraws\":$2}"
        ;;
    *)
        echo "{\"valid\":true,\"measure\":$n,\"notes\":\"LEG_NOTES\"}"
        ;;
esac
"#;
    let reset_swarm = Swarm::new(&[
        r#"
if [ -e "$PACKAGE/part3-leg3" ]; then
    echo 1 > answer
    n=$(submit answer)
    echo "$n" > leg3_num
    await judged "$n"
    results > leg3_listing
    exit 1
elif [ -e "$PACKAGE/part2-continue" ]; then
    echo 4 > answer
    n=$(submit answer)
    echo "$n" > leg2_cont_num
    await judged "$n"
    results > leg2_cont_listing
    exit 1
elif [ ! -e "$PACKAGE/leg2-active" ]; then
    await test -e "$PACKAGE/a2-done"
    echo "hold leg1 3" > answer
    submit answer > leg1_num
    await test -e "$PACKAGE/started-leg1"
    touch ready_for_replace
    idle
else
    await test -e "$PACKAGE/leg1-settled"
    ls "$session/inbox" > leg2_inbox_before
    cp "$SMENOS_RUN/record/record.json" leg2_seen_record.json
    retract 1 > ret_old_out 2> ret_old_err
    echo $? > ret_old_code
    echo 5 > answer
    n=$(submit answer)
    echo "$n" > leg2_num
    await judged "$n"
    await test -e "$PACKAGE/leg1-withdrawn"
    ls "$session/inbox" > leg2_inbox_after
    cat "$session"/inbox/*-result-1.md > leg2_inbox_verdict
    results > leg2_listing
    exit 1
fi
"#,
        r#"
if [ -e "$PACKAGE/part2-continue" ]; then
    exit 1
fi
echo 20 > answer
n=$(submit answer)
echo "$n" > a2_num
await judged "$n"
touch a2_done_marker
await test -e "$PACKAGE/withdraw-leg1"
echo "refute [2]" > answer
w=$(submit answer)
await judged "$w"
touch a2_withdrew_marker
idle
"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "command": reset_judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));

    let mut rchild = reset_swarm.spawn();
    wait_for("agent 2 judged", || {
        reset_swarm.work(2, "a2_done_marker").exists()
    });
    std::fs::write(reset_swarm.package.join("a2-done"), "").expect("mark a2 done");
    wait_for("agent 1 leg 1 in-flight judging", || {
        reset_swarm.work(1, "ready_for_replace").exists()
            && reset_swarm.package.join("started-leg1").exists()
    });
    assert_eq!(read(&reset_swarm.work(1, "leg1_num")), "1\n");
    assert_eq!(read(&reset_swarm.work(2, "a2_num")), "1\n");

    std::fs::write(reset_swarm.package.join("leg2-active"), "").expect("mark leg 2");
    let rep_out = reset_swarm
        .command("replace")
        .arg("1")
        .output()
        .expect("live replace agent 1");
    assert!(
        rep_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_out.stderr)
    );
    let rep_events = reset_swarm.events_named("agent_replaced");
    assert_eq!(rep_events.len(), 1);
    assert_eq!(rep_events[0]["leg"], 2);

    std::fs::write(reset_swarm.package.join("open-leg1"), "").expect("release leg 1 judge");
    wait_for("leg 1 global submission 2 settled on host", || {
        reset_swarm.run.join("results/1/2.json").exists()
    });
    std::fs::write(reset_swarm.package.join("leg1-settled"), "").expect("notify leg 1 settled");
    wait_for("leg 2 checked record before withdrawal", || {
        reset_swarm.work(1, "leg2_num").exists()
    });
    std::fs::write(reset_swarm.package.join("withdraw-leg1"), "").expect("trigger leg 1 withdraw");
    wait_for("agent 2 withdrew leg 1 result", || {
        reset_swarm.work(2, "a2_withdrew_marker").exists()
    });
    std::fs::write(reset_swarm.package.join("leg1-withdrawn"), "").expect("notify leg 1 withdrawn");
    wait_for("agent 1 leg 2 exited", || {
        reset_swarm
            .events_named("agent_exit")
            .iter()
            .any(|event| event["agent"] == 1)
    });
    signal(&rchild, "TERM");
    exited(&mut rchild);
    reset_swarm.wait_end("interrupted");

    let r_leg1 = reset_swarm.result("1", 2);
    assert_eq!(r_leg1["verdict"], "withdrawn", "{r_leg1}");
    assert_eq!(r_leg1["leg"], 1, "{r_leg1}");
    assert_eq!(r_leg1["leg_number"], 1, "{r_leg1}");
    assert_eq!(r_leg1["measure"], 3.0, "{r_leg1}");

    let r_leg2 = reset_swarm.result("1", 3);
    assert_eq!(r_leg2["verdict"], "valid", "{r_leg2}");
    assert_eq!(r_leg2["leg"], 2, "{r_leg2}");
    assert_eq!(r_leg2["leg_number"], 1, "{r_leg2}");
    assert_eq!(r_leg2["measure"], 5.0, "{r_leg2}");

    let seen_rec: Value =
        serde_json::from_str(&read(&reset_swarm.work(1, "leg2_seen_record.json")))
            .expect("leg2 seen record.json");
    assert_eq!(seen_rec, json!({ "id": 2, "measure": 3.0 }));
    assert_eq!(read(&reset_swarm.work(1, "leg2_inbox_before")), "");
    assert_eq!(read(&reset_swarm.work(1, "ret_old_code")), "1\n");
    assert!(read(&reset_swarm.work(1, "ret_old_err")).contains("was not found"));
    assert_eq!(read(&reset_swarm.work(1, "leg2_num")), "1\n");
    let inbox_after = read(&reset_swarm.work(1, "leg2_inbox_after"));
    assert!(
        !inbox_after.contains("withdrawn"),
        "leg 1 withdrawal must not deliver into leg 2 inbox: {inbox_after}"
    );
    let leg2_verdict = read(&reset_swarm.work(1, "leg2_inbox_verdict"));
    assert!(
        leg2_verdict.contains("Submission 1 is valid: measure 5. Notes: \"LEG_NOTES\"")
            && !leg2_verdict.contains("LEG1_SECRET_NOTES"),
        "{leg2_verdict}"
    );
    assert_eq!(
        read(&reset_swarm.work(1, "leg2_listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         1\tvalid\t5\trecord\t\"LEG_NOTES\"\n"
    );

    std::fs::write(reset_swarm.package.join("part2-continue"), "").expect("mark part 2");
    reset_swarm.continued("agents_ended");
    assert_eq!(read(&reset_swarm.work(1, "leg2_cont_num")), "2\n");
    assert_eq!(
        read(&reset_swarm.work(1, "leg2_cont_listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         2\tvalid\t4\trecord\t\"LEG_NOTES\"\n\
         1\tvalid\t5\t-\t\"LEG_NOTES\"\n"
    );

    reset_swarm.replace(1);
    let rep_events_after_offline = reset_swarm.events_named("agent_replaced");
    assert_eq!(rep_events_after_offline.len(), 2);
    assert_eq!(rep_events_after_offline[1]["leg"], 3);

    std::fs::write(reset_swarm.package.join("part3-leg3"), "").expect("mark part 3");
    reset_swarm.continued("agents_ended");
    assert_eq!(read(&reset_swarm.work(1, "leg3_num")), "1\n");
    assert_eq!(
        read(&reset_swarm.work(1, "leg3_listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         1\tvalid\t1\trecord\t\"LEG_NOTES\"\n"
    );
}

fn openai_sse_bash_with_usage(
    call_id: &str,
    command: &str,
    input_tokens: u64,
    cached_tokens: u64,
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
                    "input_tokens_details": { "cached_tokens": cached_tokens },
                    "output_tokens": output_tokens,
                }
            }
        })
    )
}

fn openai_sse_message_with_usage(
    text: &str,
    input_tokens: u64,
    cached_tokens: u64,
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
                    "input_tokens_details": { "cached_tokens": cached_tokens },
                    "output_tokens": output_tokens,
                }
            }
        })
    )
}

fn spawn_concurrent_mock_model_server(
    handler: impl Fn(&Value, usize) -> (u16, &'static str, String) + Send + Sync + 'static,
) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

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
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    return;
                }
                let mut content_length = 0_usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = trimmed.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        content_length = value.trim().parse().unwrap_or(0);
                    }
                }
                let mut body_bytes = vec![0_u8; content_length];
                if content_length > 0 && reader.read_exact(&mut body_bytes).is_err() {
                    return;
                }
                let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                seen_conn.lock().expect("lock seen").push(body.clone());
                let (status, content_type, response_body) = handler_conn(&body, index);
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    422 => "Unprocessable Entity",
                    429 => "Too Many Requests",
                    500 => "Internal Server Error",
                    _ => "Error",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response_body}",
                    response_body.len()
                );
                let mut writer = stream;
                let _ = writer.write_all(response.as_bytes());
                let _ = writer.flush();
            });
        }
    });
    (port, seen)
}

#[test]
fn relay_config_validation_rejects_invalid_thresholds_and_objective_mismatches() {
    let invalid_cases = [
        (
            json!({ "leg_budget_dollars": 0.0 }),
            "relay.leg_budget_dollars",
        ),
        (
            json!({ "leg_budget_dollars": -1.5 }),
            "relay.leg_budget_dollars",
        ),
        (
            json!({ "leg_budget_dollars": 1.0, "plateau_threshold": 0 }),
            "relay.plateau_threshold",
        ),
        (
            json!({ "leg_budget_dollars": 1.0, "plateau_threshold": 101 }),
            "relay.plateau_threshold",
        ),
        (
            json!({ "leg_budget_dollars": 1.0, "min_tool_calls": 0 }),
            "relay.min_tool_calls",
        ),
        (
            json!({ "leg_budget_dollars": 1.0, "referee_interval_seconds": 0 }),
            "relay.referee_interval_seconds",
        ),
        (
            json!({ "leg_budget_dollars": 1.0, "referee_reasoning_effort": "   " }),
            "relay.referee_reasoning_effort",
        ),
        (
            json!({ "leg_budget_dollars": 1.0, "referee_reasoning_effort": "low\n" }),
            "relay.referee_reasoning_effort",
        ),
        (
            json!({ "leg_budget_dollars": 1.0, "extra_key": true }),
            "unknown field",
        ),
        (
            json!({ "leg_budget_dollars": 1.0, "hint_first_leg": true }),
            "relay.hint_first_leg requires relay.stretch_targets: true",
        ),
        (
            json!({ "leg_budget_dollars": 1.0, "stretch_targets": false, "hint_first_leg": true }),
            "relay.hint_first_leg requires relay.stretch_targets: true",
        ),
    ];

    for (relay_cfg, expected) in invalid_cases {
        let swarm = Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"]).with("relay", relay_cfg);
        let err = swarm.refused();
        assert!(
            err.contains(expected),
            "expected {expected:?} in error, got: {err}"
        );
        assert!(!swarm.root.join("agent-ran").exists());
        assert!(!swarm.run.join("journal.jsonl").exists());
    }

    let pareto_stretch = Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"])
        .judge_metrics(json!({ "loss": "lower", "speed": "higher" }))
        .with(
            "relay",
            json!({ "leg_budget_dollars": 2.0, "stretch_targets": true }),
        );
    let pareto_err = pareto_stretch.refused();
    assert!(
        pareto_err.contains("relay.stretch_targets: true")
            && pareto_err.contains("single-direction"),
        "{pareto_err}"
    );
    assert!(!pareto_stretch.root.join("agent-ran").exists());
    assert!(!pareto_stretch.run.join("journal.jsonl").exists());

    let catalog_stretch = Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"])
        .judge_collection()
        .with(
            "relay",
            json!({ "leg_budget_dollars": 2.0, "stretch_targets": true }),
        );
    let catalog_err = catalog_stretch.refused();
    assert!(
        catalog_err.contains("relay.stretch_targets: true")
            && catalog_err.contains("single-direction"),
        "{catalog_err}"
    );
    assert!(!catalog_stretch.root.join("agent-ran").exists());
    assert!(!catalog_stretch.run.join("journal.jsonl").exists());
}

#[test]
fn single_direction_relay_defers_while_unsettled_resets_via_referee_seeds_record_and_injects_stretch_target()
 {
    use std::sync::{Arc, Mutex};

    let referee_reqs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let stretch_reqs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let agent_turns = Arc::new(Mutex::new(0_usize));

    let referee_reqs_bg = Arc::clone(&referee_reqs);
    let stretch_reqs_bg = Arc::clone(&stretch_reqs);
    let agent_turns_bg = Arc::clone(&agent_turns);

    let (port, _all_seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let has_tools = body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty());
        if !has_tools {
            let instructions = body["instructions"].as_str().unwrap_or_default();
            if instructions.contains("stretch_target") {
                stretch_reqs_bg
                    .lock()
                    .expect("lock stretch")
                    .push(body.clone());
                let reply = "Prose analysis SECRET_STRETCH_PROSE_LEAK.\n```json\n{\"stretch_target\": 9.75}\n```";
                return (
                    200,
                    "text/event-stream",
                    openai_sse_message_with_usage(reply, 10_000, 0, 5_000),
                );
            }
            referee_reqs_bg
                .lock()
                .expect("lock referee")
                .push(body.clone());
            let reply = json!({
                "decision": "RESET",
                "plateau_score": 88,
                "diagnosis": "Grinding sweep.py hyperparameters in local basin.",
            })
            .to_string();
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(&reply, 20_000, 0, 5_000),
            );
        }

        let input_str = body["input"].to_string();
        let is_leg2 = input_str.contains("Stretch target for this leg:");
        let mut turn_guard = agent_turns_bg.lock().expect("lock turns");
        *turn_guard += 1;
        let call_num = *turn_guard;
        drop(turn_guard);

        if !is_leg2 {
            match call_num {
                1 => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l1_c1",
                        "printf 'hold sub1 10\\n' > answer && submit answer > sub1_num",
                        30_000,
                        0,
                        10_000,
                    ),
                ),
                2 => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l1_c2",
                        "until [ -e \"$PACKAGE/started-sub1\" ]; do sleep 0.02; done; printf 'lr = 1e-4\\n' > sweep.py && echo 'spent $42.50 tuning sweep.py' && touch turn2_done",
                        60_000,
                        0,
                        15_000,
                    ),
                ),
                _ => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l1_c3",
                        "touch turn3_running && until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                        70_000,
                        0,
                        5_000,
                    ),
                ),
            }
        } else if input_str.contains("The run continues.") {
            if !input_str.contains("part2_sub_done") {
                (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l2_p2_c1",
                        "echo 7 > answer && submit answer > ../home/leg2_part2_num && until results | grep -q '^2\tvalid'; do sleep 0.02; done && echo part2_sub_done",
                        30_000,
                        0,
                        10_000,
                    ),
                )
            } else {
                (
                    200,
                    "text/event-stream",
                    openai_sse_message_with_usage("Completed leg 2 part 2.", 10_000, 0, 5_000),
                )
            }
        } else if !input_str.contains("leg2_sub1_judged") {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l2_c1",
                    "ls -A | sort > ../home/leg2_initial_files && cp answer ../home/seeded_answer && cp ../task.md ../home/leg2_task && echo 8 > answer && submit answer > ../home/leg2_sub1_num && until results | grep -q '^1\tvalid'; do sleep 0.02; done && results > ../home/leg2_results && echo leg2_sub1_judged",
                    30_000,
                    0,
                    10_000,
                ),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l2_c2",
                    "touch ../home/leg2_ready && until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    50_000,
                    0,
                    10_000,
                ),
            )
        }
    });

    let relay_judge = r#"n=$(cat answer); case "$n" in hold\ *) set -f; set -- $n; touch "$PACKAGE/started-$2"; until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done; echo "{\"valid\":true,\"measure\":$3,\"notes\":\"baseline $99.99 note\"}";; *) echo "{\"valid\":true,\"measure\":$n,\"notes\":\"clean\"}";; esac"#;

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!("bwrap"))
        .with("budget_dollars", json!(50.0))
        .with(
            "prices",
            json!({ "input": 10.0, "cached_input": 5.0, "output": 20.0 }),
        )
        .with("context_window_tokens", json!(1_000_000))
        .with("continue_minutes_min", json!(999.0))
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 25.0,
                "plateau_threshold": 80,
                "min_tool_calls": 2,
                "referee_interval_seconds": 3600,
                "referee_reasoning_effort": "low",
                "stretch_targets": true,
                "hint_first_leg": false,
            }),
        )
        .judge_json(json!({
            "command": relay_judge,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        }));
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for("turn 3 running while sub1 held in judge", || {
        swarm.work(1, "turn3_running").exists()
            && swarm.package.join("started-sub1").exists()
            && swarm.status().contains("\nspend\t$2.20 / $50.00\n")
    });
    assert_eq!(
        referee_reqs.lock().expect("lock referee").len(),
        0,
        "referee must defer while submission 1 is unsettled in judge"
    );

    std::fs::write(swarm.package.join("open-sub1"), "").expect("release sub1");

    wait_for("leg 2 started, seeded, and submitted", || {
        swarm.run.join("agents/1/home/leg2_ready").exists()
    });

    assert_eq!(referee_reqs.lock().expect("lock referee").len(), 1);
    let ref_body = referee_reqs.lock().expect("lock referee")[0].clone();
    assert_eq!(ref_body["reasoning"]["effort"], "low");
    let ref_input = ref_body["input"].to_string();
    assert!(ref_input.contains("sweep.py"), "{ref_input}");
    assert!(ref_input.contains("[NEW BEST]"), "{ref_input}");
    assert!(ref_input.contains("[redacted]"), "{ref_input}");
    assert!(!ref_input.contains("$42.50"), "{ref_input}");
    assert!(!ref_input.contains("$99.99"), "{ref_input}");

    assert_eq!(stretch_reqs.lock().expect("lock stretch").len(), 1);
    let stretch_body = stretch_reqs.lock().expect("lock stretch")[0].clone();
    let stretch_input = stretch_body["input"].to_string();
    assert!(stretch_input.contains("10"), "{stretch_input}");
    assert!(!stretch_input.contains("sweep.py"), "{stretch_input}");

    assert!(!swarm.work(1, "sweep.py").exists());
    assert_eq!(
        read(&swarm.run.join("agents/1/home/leg2_initial_files")),
        "answer\n"
    );
    assert_eq!(
        read(&swarm.run.join("agents/1/home/seeded_answer")),
        "hold sub1 10\n"
    );
    let leg2_task = read(&swarm.run.join("agents/1/home/leg2_task"));
    assert!(
        leg2_task.contains(
            "- Stretch target for this leg: aim for measure <= 9.75 (current record: 10)."
        ),
        "{leg2_task}"
    );
    assert!(
        !leg2_task.contains("SECRET_STRETCH_PROSE_LEAK"),
        "{leg2_task}"
    );
    assert_eq!(read(&swarm.run.join("agents/1/home/leg2_sub1_num")), "1\n");

    let snap1: Value =
        serde_json::from_str(&read(&swarm.run.join("parts/1/snapshot.json"))).expect("snap1");
    assert_eq!(snap1["relay"]["leg_budget_dollars"], 25.0);
    assert_eq!(snap1["relay"]["plateau_threshold"], 80);
    assert_eq!(snap1["relay"]["min_tool_calls"], 2);
    assert_eq!(snap1["relay"]["referee_reasoning_effort"], "low");
    assert_eq!(snap1["relay"]["stretch_targets"], true);
    assert_eq!(snap1["relay"]["hint_first_leg"], false);

    let leg_resets = swarm.events_named("leg_reset");
    assert_eq!(leg_resets.len(), 1);
    assert_eq!(leg_resets[0]["agent"], 1);
    assert_eq!(leg_resets[0]["from_leg"], 1);
    assert_eq!(leg_resets[0]["leg"], 2);
    assert_eq!(leg_resets[0]["reason"], "referee");
    assert_eq!(leg_resets[0]["plateau_score"], 88);
    assert!((leg_resets[0]["dollars"].as_f64().expect("dollars") - 2.20).abs() < 1e-9);

    let ref_events = swarm.events_named("referee_check");
    assert_eq!(ref_events.len(), 1);
    assert!(
        (ref_events[0]["referee_spend_dollars"]
            .as_f64()
            .expect("ref spend")
            - 0.30)
            .abs()
            < 1e-9
    );

    let stretch_events = swarm.events_named("stretch_target");
    assert_eq!(stretch_events.len(), 1);
    assert_eq!(stretch_events[0]["stretch_target"], 9.75);
    assert!(
        (stretch_events[0]["referee_spend_dollars"]
            .as_f64()
            .expect("stretch spend")
            - 0.20)
            .abs()
            < 1e-9
    );

    wait_for(
        "status reflects leg 1 frozen + leg 2 live + referee spend",
        || {
            let st = swarm.status();
            st.contains("\nspend\t$3.90 / $50.00\n") && st.contains("\nreferee_spend\t$0.50\n")
        },
    );

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let status_after_part1 = swarm.status();
    assert!(
        status_after_part1.contains("\nspend\t$3.90 / $50.00\n"),
        "{status_after_part1}"
    );
    assert!(
        status_after_part1.contains("\nreferee_spend\t$0.50\n"),
        "{status_after_part1}"
    );
    assert!(status_after_part1.contains("leg 2"), "{status_after_part1}");

    swarm.continued("agents_finished");
    assert_eq!(read(&swarm.run.join("agents/1/home/leg2_part2_num")), "2\n");
    let status_after_part2 = swarm.status();
    assert!(
        status_after_part2.contains("\nspend\t$4.60 / $50.00\n"),
        "{status_after_part2}"
    );
    assert!(
        status_after_part2.contains("\nreferee_spend\t$0.50\n"),
        "{status_after_part2}"
    );
}

#[test]
fn leg_budget_reset_with_late_inflight_pareto_win_and_sparse_frontier_seeding() {
    use std::sync::{Arc, Mutex};

    let leg1_turns = Arc::new(Mutex::new(0_usize));
    let leg2_turns = Arc::new(Mutex::new(0_usize));
    let leg3_turns = Arc::new(Mutex::new(0_usize));

    let l1_bg = Arc::clone(&leg1_turns);
    let l2_bg = Arc::clone(&leg2_turns);
    let l3_bg = Arc::clone(&leg3_turns);

    let (port, _seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let has_tools = body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty());
        if !has_tools {
            let reply = json!({
                "decision": "RESET",
                "plateau_score": 92,
                "diagnosis": "Perturbing along the same loss-speed curve.",
            })
            .to_string();
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(&reply, 100, 0, 50),
            );
        }

        let input_str = body["input"].to_string();
        if input_str.contains("Your working directory was seeded with the files of frontier entry")
        {
            let mut g = l3_bg.lock().expect("l3");
            *g += 1;
            let t = *g;
            drop(g);
            if t == 1 {
                return (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l3_c1",
                        "ls -A | sort > ../home/l3_files && cp answer ../home/l3_seeded_answer && cp ../task.md ../home/l3_task && touch ../home/l3_done",
                        100,
                        0,
                        50,
                    ),
                );
            }
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Leg 3 verified sparse seed.", 100, 0, 50),
            );
        }

        if input_str.contains("LEG2_MARKER_READY") || *l1_bg.lock().expect("l1") >= 2 {
            let mut g = l2_bg.lock().expect("l2");
            *g += 1;
            let t = *g;
            drop(g);
            if t == 1 {
                return (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l2_c1",
                        "touch ../home/l2_started && until [ -e \"$PACKAGE/p1-settled\" ]; do sleep 0.02; done && ls -A ../inbox > ../home/l2_inbox_after_p1 && cp \"$SMENOS_RUN/frontier/frontier.json\" ../home/l2_frontier_after_p1.json && touch ../home/l2_checked_p1 && until [ -e \"$PACKAGE/allow-l2-reset\" ]; do sleep 0.02; done && printf '{\"valid\":true,\"metrics\":{\"loss\":20.0,\"speed\":100.0},\"notes\":\"p2_extreme\"}\\n' > answer && submit answer && printf '{\"valid\":true,\"metrics\":{\"loss\":19.0,\"speed\":96.0},\"notes\":\"p3_crowded\"}\\n' > answer && submit answer && printf '{\"valid\":true,\"metrics\":{\"loss\":5.0,\"speed\":75.0},\"notes\":\"p4_sparse\"}\\n' > answer && submit answer && until results | grep -q '^3\tvalid'; do sleep 0.02; done && echo LEG2_MARKER_READY",
                        500,
                        0,
                        100,
                    ),
                );
            }
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Leg 2 pausing on exit 0.", 500, 0, 100),
            );
        }

        let mut g = l1_bg.lock().expect("l1");
        *g += 1;
        let t = *g;
        drop(g);
        if t == 1 {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l1_c1",
                    "printf 'hold p1 {\"valid\":true,\"metrics\":{\"loss\":1.0,\"speed\":10.0},\"notes\":\"L1_WIN\"}\\n' > answer && submit answer > ../home/l1_num && until [ -e \"$PACKAGE/started-p1\" ]; do sleep 0.02; done",
                    1_000,
                    0,
                    0,
                ),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l1_c2",
                    "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    1_500,
                    0,
                    0,
                ),
            )
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!("bwrap"))
        .with("judge_concurrency", json!(2))
        .with("max_pending_per_agent", json!(4))
        .with("budget_dollars", json!(50.0))
        .with(
            "prices",
            json!({ "input": 100.0, "cached_input": 0.0, "output": 100.0 }),
        )
        .with("context_window_tokens", json!(100_000))
        .with("continue_minutes_min", json!(0.0))
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 0.20,
                "plateau_threshold": 80,
                "min_tool_calls": 1,
                "referee_interval_seconds": 3600,
            }),
        )
        .judge_metrics(json!({ "loss": "lower", "speed": "higher" }));
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for(
        "leg 1 hit leg_budget and leg 2 started while p1 still held",
        || {
            swarm.events_named("leg_reset").len() == 1
                && swarm.run.join("agents/1/home/l2_started").exists()
        },
    );
    assert!(!swarm.run.join("results/1/1.json").exists());
    assert_eq!(swarm.events_named("leg_reset")[0]["reason"], "leg_budget");

    std::fs::write(swarm.package.join("open-p1"), "").expect("release p1");
    wait_for("p1 settled on host", || {
        swarm.run.join("results/1/1.json").exists()
    });
    std::fs::write(swarm.package.join("p1-settled"), "").expect("mark p1 settled");
    wait_for("leg 2 checked inbox and frontier after p1", || {
        swarm.run.join("agents/1/home/l2_checked_p1").exists()
    });
    assert_eq!(
        read(&swarm.run.join("agents/1/home/l2_inbox_after_p1")),
        "",
        "late settlement of leg 1 submission must not deliver stale inbox message to leg 2"
    );
    let l2_frontier_after_p1: Value = serde_json::from_str(&read(
        &swarm.run.join("agents/1/home/l2_frontier_after_p1.json"),
    ))
    .expect("l2_frontier_after_p1.json");
    assert_eq!(
        l2_frontier_after_p1,
        json!([{ "id": 1, "metrics": { "loss": 1.0, "speed": 10.0 } }])
    );
    std::fs::write(swarm.package.join("allow-l2-reset"), "").expect("allow l2 reset");

    wait_for("leg 3 seeded with sparse frontier entry", || {
        swarm.run.join("agents/1/home/l3_done").exists()
    });

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let leg_resets = swarm.events_named("leg_reset");
    assert_eq!(leg_resets.len(), 2);
    assert_eq!(leg_resets[0]["reason"], "leg_budget");
    assert_eq!(leg_resets[1]["reason"], "referee");
    assert_eq!(leg_resets[1]["leg"], 3);

    assert!(!swarm.run.join("agents/1/home/l2_checked_p1").exists());
    assert_eq!(read(&swarm.run.join("agents/1/home/l3_files")), "answer\n");
    let seeded_answer = read(&swarm.run.join("agents/1/home/l3_seeded_answer"));
    assert!(
        seeded_answer.contains("\"loss\":5.0") && seeded_answer.contains("\"speed\":75.0"),
        "expected sparse frontier entry 4 (loss=5, speed=75), got: {seeded_answer}"
    );
    let l3_task = read(&swarm.run.join("agents/1/home/l3_task"));
    assert!(
        l3_task.contains("- Your working directory was seeded with the files of frontier entry 4 (loss=5 speed=75)."),
        "{l3_task}"
    );

    let frontier_json: Value =
        serde_json::from_str(&read(&swarm.run.join("frontier/frontier.json")))
            .expect("frontier.json");
    assert_eq!(frontier_json.as_array().expect("array").len(), 4);
}

#[test]
fn catalog_referee_reset_wipes_work_clean_while_preserving_readonly_catalog() {
    use std::sync::{Arc, Mutex};

    let leg1_turns = Arc::new(Mutex::new(0_usize));
    let leg2_started = Arc::new(Mutex::new(false));
    let referee_prompts = Arc::new(Mutex::new(Vec::<String>::new()));

    let l1_bg = Arc::clone(&leg1_turns);
    let l2_bg = Arc::clone(&leg2_started);
    let ref_bg = Arc::clone(&referee_prompts);

    let (port, _seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let has_tools = body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty());
        if !has_tools {
            ref_bg
                .lock()
                .expect("ref")
                .push(body["instructions"].as_str().unwrap_or_default().to_owned());
            *l2_bg.lock().expect("l2") = true;
            let reply = json!({
                "decision": "RESET",
                "plateau_score": 91,
                "diagnosis": "Re-auditing vault/reentrancy without opening a new attack surface.",
            })
            .to_string();
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(&reply, 500, 0, 100),
            );
        }

        if *l2_bg.lock().expect("l2") {
            let input_str = body["input"].to_string();
            if !input_str.contains("CATALOG_LEG2_CHECKED") {
                return (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "cat_l2_c1",
                        "ls -A > ../home/leg2_work_ls && cp \"$SMENOS_RUN/catalog/catalog.json\" ../home/leg2_catalog.json && cp \"$SMENOS_RUN/catalog/1/poc.txt\" ../home/leg2_poc.txt && echo CATALOG_LEG2_CHECKED && touch ../home/leg2_done",
                        500,
                        0,
                        100,
                    ),
                );
            }
            return (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cat_l2_c2",
                    "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    500,
                    0,
                    100,
                ),
            );
        }

        let mut g = l1_bg.lock().expect("l1");
        *g += 1;
        let t = *g;
        drop(g);
        match t {
            1 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cat_l1_c1",
                    "printf '{\"valid\":true,\"dedup_key\":\"vault/reentrancy\",\"tags\":{\"severity\":\"high\"},\"notes\":\"confirmed\"}\\n' > poc.txt && submit poc.txt && until results | grep -q '^1\tvalid'; do sleep 0.02; done && echo scratch > notes.txt && echo fuzz > fuzz.py",
                    500,
                    0,
                    100,
                ),
            ),
            2 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cat_l1_c2",
                    "echo 'circling on vault/reentrancy' >> notes.txt",
                    600,
                    0,
                    100,
                ),
            ),
            _ => (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Checked vault/reentrancy again.", 700, 0, 50),
            ),
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!("bwrap"))
        .with("continue_minutes_min", json!(0.0))
        .with("context_window_tokens", json!(100_000))
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 10.0,
                "plateau_threshold": 80,
                "min_tool_calls": 2,
                "referee_interval_seconds": 3600,
            }),
        )
        .judge_json(json!({
            "command": "cat poc.txt",
            "objective": { "kind": "catalog" },
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        }));
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for("leg 2 checked empty work and intact catalog", || {
        swarm.run.join("agents/1/home/leg2_done").exists()
    });

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    assert_eq!(read(&swarm.run.join("agents/1/home/leg2_work_ls")), "");
    let cat_json: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/home/leg2_catalog.json")))
            .expect("leg2 catalog.json");
    assert_eq!(
        cat_json,
        json!([{
            "id": 1,
            "dedup_key": "vault/reentrancy",
            "tags": { "severity": "high" }
        }])
    );
    assert!(read(&swarm.run.join("agents/1/home/leg2_poc.txt")).contains("vault/reentrancy"));
    let prompts = referee_prompts.lock().expect("ref");
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("dedup_key"), "{}", prompts[0]);
    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0]["reason"], "referee");
    assert_eq!(resets[0]["plateau_score"], 91);
}

#[test]
fn relay_context_window_cap_first_leg_fallback_stretch_below_threshold_continue_and_referee_usage_limit_quiesce()
 {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let turn_counter = Arc::new(Mutex::new(0_usize));
    let stretch_calls = Arc::new(Mutex::new(0_usize));
    let tc_bg = Arc::clone(&turn_counter);
    let sc_bg = Arc::clone(&stretch_calls);

    let (port, _seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let has_tools = body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty());
        if !has_tools {
            let instructions = body["instructions"].as_str().unwrap_or_default();
            if instructions.contains("stretch_target") {
                let mut sc = sc_bg.lock().expect("sc");
                *sc += 1;
                let bad_reply = json!({ "stretch_target": 15.0 }).to_string();
                return (
                    200,
                    "text/event-stream",
                    openai_sse_message_with_usage(&bad_reply, 100, 0, 20),
                );
            }
            let below_reply = json!({
                "decision": "RESET",
                "plateau_score": 79,
                "diagnosis": "Below threshold 80 so must continue.",
            })
            .to_string();
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(&below_reply, 100, 0, 20),
            );
        }

        let mut tc = tc_bg.lock().expect("tc");
        *tc += 1;
        let t = *tc;
        drop(tc);

        match t {
            1 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cw_c1",
                    "cp ../task.md ../home/leg1_task && echo 4 > answer && submit answer && until results | grep -q '^1\tvalid'; do sleep 0.02; done && echo dirty > unshared.txt",
                    200,
                    0,
                    50,
                ),
            ),
            2 => (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Pausing on leg 1.", 250, 0, 50),
            ),
            3 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cw_c3",
                    "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    9_000,
                    0,
                    1_500,
                ),
            ),
            4 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cw_c4",
                    "ls -A | sort > ../home/leg2_files && cp answer ../home/leg2_seeded_answer && cp ../task.md ../home/leg2_task && touch ../home/leg2_done",
                    200,
                    0,
                    50,
                ),
            ),
            _ => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cw_c5",
                    "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    200,
                    0,
                    50,
                ),
            ),
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .starting_record("10\n")
        .with("sandbox", json!("bwrap"))
        .with("isolated", json!(true))
        .with("context_window_tokens", json!(10_000))
        .with("continue_minutes_min", json!(0.0))
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 50.0,
                "plateau_threshold": 80,
                "min_tool_calls": 1,
                "referee_interval_seconds": 3600,
                "stretch_targets": true,
                "hint_first_leg": true,
            }),
        );
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for("leg 2 after context_window reset", || {
        swarm.run.join("agents/1/home/leg2_done").exists()
    });
    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let stretch_ev = swarm.events_named("stretch_target");
    assert_eq!(stretch_ev.len(), 2);
    assert_eq!(stretch_ev[0]["leg"], 1);
    assert_eq!(stretch_ev[0]["fallback"], true);
    assert!((stretch_ev[0]["stretch_target"].as_f64().expect("t1") - 9.8).abs() < 1e-9);
    assert_eq!(stretch_ev[1]["leg"], 2);
    assert_eq!(stretch_ev[1]["fallback"], true);
    assert!((stretch_ev[1]["stretch_target"].as_f64().expect("t2") - 3.92).abs() < 1e-9);

    let ref_ev = swarm.events_named("referee_check");
    assert_eq!(ref_ev.len(), 1);
    assert_eq!(ref_ev[0]["decision"], "RESET");
    assert_eq!(ref_ev[0]["plateau_score"], 79);

    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0]["reason"], "context_window");
    assert_eq!(resets[0]["from_leg"], 1);
    assert_eq!(resets[0]["leg"], 2);

    assert_eq!(
        read(&swarm.run.join("agents/1/home/leg2_files")),
        "answer\n"
    );
    assert_eq!(
        read(&swarm.run.join("agents/1/home/leg2_seeded_answer")),
        "10\n"
    );
    let leg2_task = read(&swarm.run.join("agents/1/home/leg2_task"));
    assert!(
        leg2_task.contains(
            "- Stretch target for this leg: aim for measure <= 3.92 (current record: 4)."
        ),
        "{leg2_task}"
    );

    let anthropic_listener = TcpListener::bind("127.0.0.1:0").expect("bind anthropic mock");
    let anthropic_port = anthropic_listener.local_addr().expect("addr").port();
    let anth_turns = Arc::new(Mutex::new(0_usize));
    let anth_turns_bg = Arc::clone(&anth_turns);
    std::thread::spawn(move || {
        for stream in anthropic_listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0_usize;
            let mut api_key: Option<String> = None;
            let mut has_auth = false;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    } else if k.eq_ignore_ascii_case("x-api-key") {
                        api_key = Some(v.trim().to_owned());
                    } else if k.eq_ignore_ascii_case("authorization") {
                        has_auth = true;
                    }
                }
            }
            assert_eq!(api_key.as_deref(), Some("sk-ant-api03-test"));
            assert!(!has_auth, "anthropic requests must not send authorization");
            let mut buf = vec![0_u8; content_length];
            let _ = reader.read_exact(&mut buf);
            let body: Value = serde_json::from_slice(&buf).unwrap_or(Value::Null);
            let has_tools = body.get("tools").is_some();
            let mut writer = stream;
            if has_tools {
                let mut g = anth_turns_bg.lock().expect("anth_turns");
                *g += 1;
                let cmd = if *g == 1 {
                    "{\"command\":\"touch a1_ran\"}"
                } else {
                    "{\"command\":\"until [ -e \\\"$PACKAGE/never-open\\\" ]; do sleep 0.05; done\"}"
                };
                drop(g);
                let sse = format!(
                    "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_stop\ndata: {}\n\nevent: message_delta\ndata: {}\n\nevent: message_stop\ndata: {}\n\n",
                    json!({"type":"message_start","message":{"usage":{"input_tokens":600,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu_1","name":"bash","input":{}}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":cmd}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":20}}),
                    json!({"type":"message_stop"})
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = writer.write_all(resp.as_bytes());
            } else {
                let err_body = json!({"error":{"message":"Usage limit reached"}}).to_string();
                let resp = format!(
                    "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                    err_body.len()
                );
                let _ = writer.write_all(resp.as_bytes());
            }
            let _ = writer.flush();
        }
    });

    let openrouter_turns = Arc::new(Mutex::new(0_usize));
    let or_ref_done = Arc::new(Mutex::new(false));
    let or_bg = Arc::clone(&openrouter_turns);
    let or_ref_bg = Arc::clone(&or_ref_done);
    let (or_port, _or_seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let has_tools = body.get("tools").is_some();
        if !has_tools {
            *or_ref_bg.lock().expect("or_ref") = true;
            let non_sse = json!({
                "choices": [{
                    "message": {
                        "content": "{\"decision\":\"CONTINUE\",\"plateau_score\":15,\"diagnosis\":\"Exploring actively.\"}"
                    }
                }],
                "usage": {
                    "prompt_tokens": 300,
                    "prompt_tokens_details": { "cached_tokens": 0 },
                    "completion_tokens": 25
                }
            })
            .to_string();
            return (200, "application/json", non_sse);
        }
        let mut g = or_bg.lock().expect("or");
        *g += 1;
        let t = *g;
        drop(g);
        if t == 1 {
            let chunk1 = json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "or_tc_1",
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": "{\"command\":\"echo or_step1\"}"
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            });
            let chunk2 = json!({
                "choices": [{ "delta": {}, "finish_reason": "tool_calls" }],
                "usage": { "prompt_tokens": 700, "completion_tokens": 30 }
            });
            (
                200,
                "text/event-stream",
                format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n"),
            )
        } else if t == 2 {
            let chunk1 = json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "or_tc_2",
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": "{\"command\":\"until [ -e \\\"$PACKAGE/a1-quiesced\\\" ]; do sleep 0.02; done && echo or_ok\"}"
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            });
            let chunk2 = json!({
                "choices": [{ "delta": {}, "finish_reason": "tool_calls" }],
                "usage": { "prompt_tokens": 750, "completion_tokens": 30 }
            });
            (
                200,
                "text/event-stream",
                format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n"),
            )
        } else {
            let chunk1 = json!({
                "choices": [{
                    "delta": { "content": "OpenRouter agent done." },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 800, "completion_tokens": 20 }
            });
            (
                200,
                "text/event-stream",
                format!("data: {chunk1}\n\ndata: [DONE]\n\n"),
            )
        }
    });

    let multi = configure_real_agent(Swarm::new(&["exit 1", "exit 1"]), or_port);
    let anth_dir = multi.root.join("auth-anthropic");
    let or_dir = multi.root.join("auth-openrouter");
    std::fs::create_dir_all(&anth_dir).expect("anth dir");
    std::fs::create_dir_all(&or_dir).expect("or dir");
    std::fs::write(
        anth_dir.join("auth.json"),
        json!({ "api_key": "sk-ant-api03-test" }).to_string(),
    )
    .expect("write anth auth");
    std::fs::write(
        or_dir.join("auth.json"),
        json!({ "api_key": "sk-or-v1-test" }).to_string(),
    )
    .expect("write or auth");

    let multi = multi
        .with("sandbox", json!("bwrap"))
        .with("provider", json!("openrouter"))
        .with("model", json!("or-model"))
        .with("api_base", json!(format!("http://127.0.0.1:{or_port}/v1")))
        .with("auth_file", json!(or_dir.join("auth.json")))
        .with("context_window_tokens", json!(10_000))
        .with("continue_minutes_min", json!(999.0))
        .with(
            "roles",
            json!([
                {
                    "name": "claude-worker",
                    "count": 1,
                    "provider": "anthropic",
                    "model": "claude-test",
                    "api_base": format!("http://127.0.0.1:{anthropic_port}/v1"),
                    "auth_file": anth_dir.join("auth.json"),
                    "max_output_tokens": 1024,
                },
                {
                    "name": "or-worker",
                    "count": 1,
                }
            ]),
        )
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 50.0,
                "plateau_threshold": 80,
                "min_tool_calls": 1,
                "referee_interval_seconds": 3600,
            }),
        );

    let multi_child = multi.spawn();
    wait_for(
        "agent 1 quiesced by referee usage limit and agent 2 referee ran",
        || !multi.events_named("agent_quiesced").is_empty() && *or_ref_done.lock().expect("or_ref"),
    );
    std::fs::write(multi.package.join("a1-quiesced"), "").expect("mark a1 quiesced");
    let out = finished(multi_child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(multi.end()["reason"], "agents_finished");
    let quiesced = multi.events_named("agent_quiesced");
    assert_eq!(quiesced.len(), 1);
    assert_eq!(quiesced[0]["agent"], 1);
    assert_eq!(quiesced[0]["reason"], "usage_limit");
    let or_checks = multi.events_named("referee_check");
    assert_eq!(or_checks.len(), 1);
    assert_eq!(or_checks[0]["agent"], 2);
    assert_eq!(or_checks[0]["decision"], "CONTINUE");
}

#[test]
fn swarm_live_modify_and_replace_no_brief_clears_role_brief_and_rejects_conflicts() {
    let usage_out = swarm_command().output().expect("run swarm usage");
    assert_eq!(usage_out.status.code(), Some(2));
    let usage_err = String::from_utf8_lossy(&usage_out.stderr);
    assert!(
        usage_err.contains("smenos replace <run> <agent> [--brief <file> | --no-brief]"),
        "{usage_err}"
    );
    assert!(
        usage_err.contains("smenos modify <run> <agent> [--brief <file> | --no-brief]"),
        "{usage_err}"
    );

    let norole = Swarm::new(&["touch ready\nidle\n"]).with("minutes", json!(2.0));
    let mut norole_child = norole.spawn();
    wait_for("norole agent ready", || {
        norole.work(1, "ready").exists() && norole.run.join("control.sock").exists()
    });
    for subcmd in ["modify", "replace"] {
        let out = norole
            .command(subcmd)
            .args(["1", "--no-brief"])
            .output()
            .expect("no-brief without roles");
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(
                "this run has no roles configured; omit --no-brief or configure roles before `smenos continue`"
            ),
            "subcmd={subcmd} stderr={stderr}"
        );
    }
    signal(&norole_child, "INT");
    exited(&mut norole_child);
    norole.wait_end("interrupted");

    let swarm = Swarm::new(&[
        r#"
echo "keep-session" > sentinel
touch ready
await sh -c 'ls "$1/inbox"/*-modified.md >/dev/null 2>&1' _ "$session"
cat "$session/inbox"/*-modified.md > modified_notice
rm -f "$session/inbox"/*-modified.md
touch saw_modified
idle
"#,
        r#"
cp "$session/task.md" seen_task
if grep -q "Replaced brief-less" "$session"/inbox/*.md 2>/dev/null; then
  touch replaced_ready
else
  touch ready_1
fi
idle
"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with("minutes", json!(2.0));

    let initial_brief = swarm.brief("initial.md", b"Initial falsifier brief.\n");
    let alt_brief = swarm.brief("alt.md", b"Alternate brief.\n");
    let swarm = swarm.with(
        "roles",
        json!([
            { "name": "breaker", "count": 2, "brief": &initial_brief },
        ]),
    );

    for subcmd in ["modify", "replace"] {
        let both_1 = swarm
            .command(subcmd)
            .args([
                "1",
                "--brief",
                alt_brief.to_str().expect("alt_brief"),
                "--no-brief",
            ])
            .output()
            .expect("brief then no-brief");
        assert!(!both_1.status.success());
        let err_1 = String::from_utf8_lossy(&both_1.stderr);
        assert!(
            err_1.contains("cannot combine --brief and --no-brief"),
            "subcmd={subcmd} err={err_1}"
        );

        let both_2 = swarm
            .command(subcmd)
            .args([
                "1",
                "--no-brief",
                "--brief",
                alt_brief.to_str().expect("alt_brief"),
            ])
            .output()
            .expect("no-brief then brief");
        assert!(!both_2.status.success());
        let err_2 = String::from_utf8_lossy(&both_2.stderr);
        assert!(
            err_2.contains("cannot combine --brief and --no-brief"),
            "subcmd={subcmd} err={err_2}"
        );

        let dup = swarm
            .command(subcmd)
            .args(["1", "--no-brief", "--no-brief"])
            .output()
            .expect("duplicate no-brief");
        assert!(!dup.status.success());
        assert!(
            String::from_utf8_lossy(&dup.stderr).contains("--no-brief was given more than once"),
            "{}",
            String::from_utf8_lossy(&dup.stderr)
        );

        let inline_val = swarm
            .command(subcmd)
            .args(["1", "--no-brief=true"])
            .output()
            .expect("inline value on no-brief");
        assert!(!inline_val.status.success());
        assert!(
            String::from_utf8_lossy(&inline_val.stderr)
                .contains("--no-brief does not take a value"),
            "{}",
            String::from_utf8_lossy(&inline_val.stderr)
        );
    }

    let mut child = swarm.spawn();
    let sock = swarm.run.join("control.sock");
    wait_for("both role agents ready", || {
        swarm.work(1, "ready").exists() && swarm.work(2, "ready_1").exists() && sock.exists()
    });

    assert!(
        read(&swarm.run.join("agents/1/task.md"))
            .contains("\n## Brief\n\nInitial falsifier brief.\n")
    );
    assert!(
        read(&swarm.run.join("agents/2/task.md"))
            .contains("\n## Brief\n\nInitial falsifier brief.\n")
    );

    for cmd_name in ["modify", "replace"] {
        let payload = format!(
            "{{\"command\":\"{cmd_name}\",\"agent\":1,\"brief\":{},\"no_brief\":true}}\n",
            serde_json::to_string(&alt_brief).expect("json brief path")
        );
        let reply = control_roundtrip(&sock, payload.as_bytes());
        assert_eq!(reply["status"], json!("error"), "{reply}");
        assert!(
            reply["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("cannot combine --brief and --no-brief")),
            "{reply}"
        );
    }

    let mod_clear = swarm
        .command("modify")
        .args(["1", "--no-brief"])
        .output()
        .expect("modify agent 1 --no-brief");
    assert!(
        mod_clear.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_clear.stderr)
    );
    let mod_stdout = String::from_utf8_lossy(&mod_clear.stdout);
    assert!(mod_stdout.contains("updated in place"), "{mod_stdout}");
    assert!(mod_stdout.contains("task_changed true"), "{mod_stdout}");

    wait_for("agent 1 observed task_changed notice", || {
        swarm.work(1, "saw_modified").exists()
    });
    assert_eq!(read(&swarm.work(1, "sentinel")), "keep-session\n");
    assert!(
        read(&swarm.work(1, "modified_notice")).contains("$SMENOS_SESSION/task.md changed"),
        "{}",
        read(&swarm.work(1, "modified_notice"))
    );
    let task1_cleared = read(&swarm.run.join("agents/1/task.md"));
    assert!(!task1_cleared.contains("## Brief"), "{task1_cleared}");
    assert!(
        !task1_cleared.contains("Initial falsifier brief."),
        "{task1_cleared}"
    );

    let mod_again = swarm
        .command("modify")
        .args(["1", "--no-brief"])
        .output()
        .expect("modify agent 1 --no-brief idempotent");
    assert!(
        mod_again.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_again.stderr)
    );
    let mod_again_stdout = String::from_utf8_lossy(&mod_again.stdout);
    assert!(
        mod_again_stdout.contains("task_changed false"),
        "{mod_again_stdout}"
    );

    let modified_events = swarm.events_named("agent_modified");
    assert_eq!(modified_events.len(), 2);
    assert_eq!(modified_events[0]["task_changed"], json!(true));
    assert_eq!(modified_events[0]["restarted"], json!(false));
    assert_eq!(modified_events[1]["task_changed"], json!(false));
    assert_eq!(modified_events[1]["restarted"], json!(false));

    let rep_clear = swarm
        .command("replace")
        .args([
            "2",
            "--role",
            "constructor",
            "--no-brief",
            "--message",
            "Replaced brief-less",
        ])
        .output()
        .expect("replace agent 2 --no-brief");
    assert!(
        rep_clear.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_clear.stderr)
    );
    let rep_stdout = String::from_utf8_lossy(&rep_clear.stdout);
    assert!(rep_stdout.contains("replaced agent 2 live"), "{rep_stdout}");
    assert!(rep_stdout.contains("role constructor"), "{rep_stdout}");

    wait_for("replaced agent 2 started brief-less", || {
        swarm.work(2, "replaced_ready").exists()
    });
    assert!(!swarm.work(2, "ready_1").exists());
    let task2_cleared = read(&swarm.work(2, "seen_task"));
    assert!(!task2_cleared.contains("## Brief"), "{task2_cleared}");
    assert!(
        !task2_cleared.contains("Initial falsifier brief."),
        "{task2_cleared}"
    );
    assert!(
        swarm.status().contains("\n2\tconstructor\trunning\t2\t"),
        "{}",
        swarm.status()
    );

    let mod_reattach = swarm
        .command("modify")
        .args(["1", "--brief", alt_brief.to_str().expect("alt_brief")])
        .output()
        .expect("reattach brief to agent 1");
    assert!(
        mod_reattach.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_reattach.stderr)
    );
    assert!(read(&swarm.run.join("agents/1/task.md")).contains("\n## Brief\n\nAlternate brief.\n"));

    let rep_alone = swarm
        .command("replace")
        .args(["1", "--no-brief"])
        .output()
        .expect("replace agent 1 --no-brief alone");
    assert!(
        rep_alone.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_alone.stderr)
    );
    wait_for("replaced agent 1 ready on leg 2", || {
        swarm.work(1, "ready").exists() && swarm.status().contains("\n1\tbreaker\trunning\t2\t")
    });
    let task1_replaced = read(&swarm.run.join("agents/1/task.md"));
    assert!(!task1_replaced.contains("## Brief"), "{task1_replaced}");
    assert!(
        !task1_replaced.contains("Alternate brief."),
        "{task1_replaced}"
    );

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let offline_mod = swarm
        .command("modify")
        .args(["1", "--no-brief"])
        .output()
        .expect("offline modify --no-brief");
    assert!(!offline_mod.status.success());
    assert!(
        String::from_utf8_lossy(&offline_mod.stderr).contains("is not active"),
        "{}",
        String::from_utf8_lossy(&offline_mod.stderr)
    );

    let offline_rep = swarm
        .command("replace")
        .args(["1", "--no-brief"])
        .output()
        .expect("offline replace --no-brief");
    assert!(!offline_rep.status.success());
    assert!(
        String::from_utf8_lossy(&offline_rep.stderr)
            .contains("live replace options require a running swarm"),
        "{}",
        String::from_utf8_lossy(&offline_rep.stderr)
    );
}

#[test]
fn relay_single_direction_hides_live_record_seeds_leg_one_and_live_replace_and_preserves_hints_on_continue()
 {
    let (port, _seen) = spawn_concurrent_mock_model_server(move |_body, _| {
        let reply = json!({ "stretch_target": 18.5 }).to_string();
        (
            200,
            "text/event-stream",
            openai_sse_message_with_usage(&reply, 100, 0, 20),
        )
    });

    let swarm = Swarm::new(&[r#"
if [ -e "$PACKAGE/part2-continue" ]; then
    cp "$session/task.md" "$session/home/part2_task"
    cat "$session"/inbox/*-continues.md > "$session/home/part2_inbox"
    exit 1
elif [ -e "$PACKAGE/after-replace" ]; then
    ls "$SMENOS_RUN" | sort > "$session/home/leg2_seen_run"
    ls -A | sort > "$session/home/leg2_work_files"
    if [ -f answer ]; then
        cp answer "$session/home/leg2_seeded_answer"
    fi
    cp "$session/task.md" "$session/home/leg2_task"
    cat "$session"/inbox/*-modified.md > "$session/home/leg2_inbox" 2>/dev/null || true
    touch "$session/home/leg2_ready"
    idle
else
    ls "$SMENOS_RUN" | sort > "$session/home/leg1_seen_run"
    if [ -e "$SMENOS_RUN/record" ]; then
        echo PRESENT > "$session/home/leg1_record_mount"
    else
        echo ABSENT > "$session/home/leg1_record_mount"
    fi
    ls -A | sort > "$session/home/leg1_work_files"
    if [ -f answer ]; then
        cp answer "$session/home/leg1_seeded_answer"
    fi
    cp "$session/task.md" "$session/home/leg1_task"
    echo 20 > answer
    n=$(submit answer)
    await judged "$n"
    touch "$session/home/leg1_ready"
    idle
fi
"#])
    .starting_record("50\n")
    .with("sandbox", json!("bwrap"))
    .with("minutes", json!(2.0))
    .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
    .with(
        "relay",
        json!({
            "leg_budget_dollars": 10.0,
            "stretch_targets": true,
            "hint_first_leg": false,
        }),
    );
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for("leg 1 ready and submission settled", || {
        swarm.run.join("agents/1/home/leg1_ready").exists()
            && swarm.run.join("control.sock").exists()
    });

    let leg1_seen_run = read(&swarm.run.join("agents/1/home/leg1_seen_run"));
    let leg1_record_mount = read(&swarm.run.join("agents/1/home/leg1_record_mount"));
    let leg1_work_files = read(&swarm.run.join("agents/1/home/leg1_work_files"));
    let leg1_seeded_answer = swarm
        .run
        .join("agents/1/home/leg1_seeded_answer")
        .exists()
        .then(|| read(&swarm.run.join("agents/1/home/leg1_seeded_answer")));
    let leg1_task = read(&swarm.run.join("agents/1/home/leg1_task"));
    let host_record_after_leg1: Value =
        serde_json::from_str(&read(&swarm.run.join("record/record.json")))
            .expect("host record.json");

    std::fs::write(swarm.package.join("after-replace"), "").expect("mark after-replace");
    let rep = swarm
        .command("replace")
        .args(["1", "--message", "Fresh replaced leg"])
        .output()
        .expect("live replace agent 1");
    assert!(
        rep.status.success(),
        "{}",
        String::from_utf8_lossy(&rep.stderr)
    );

    wait_for("replaced leg 2 ready", || {
        swarm.run.join("agents/1/home/leg2_ready").exists()
    });

    let leg2_seen_run = read(&swarm.run.join("agents/1/home/leg2_seen_run"));
    let leg2_work_files = read(&swarm.run.join("agents/1/home/leg2_work_files"));
    let leg2_seeded_answer = swarm
        .run
        .join("agents/1/home/leg2_seeded_answer")
        .exists()
        .then(|| read(&swarm.run.join("agents/1/home/leg2_seeded_answer")));
    let leg2_task = read(&swarm.run.join("agents/1/home/leg2_task"));
    let leg2_inbox = read(&swarm.run.join("agents/1/home/leg2_inbox"));

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    assert_eq!(leg1_seen_run, "agents\nbin\nsubmit\n");
    assert_eq!(leg1_record_mount, "ABSENT\n");
    assert_eq!(leg1_work_files, "answer\n");
    assert_eq!(leg1_seeded_answer.as_deref(), Some("50\n"));
    assert!(
        leg1_task.contains(
            "- Your working directory was seeded with the current record files (measure: 50)."
        ),
        "{leg1_task}"
    );
    assert!(!leg1_task.contains("read-only in"), "{leg1_task}");
    assert!(!leg1_task.contains("record.json"), "{leg1_task}");
    assert_eq!(host_record_after_leg1, json!({ "id": 1, "measure": 20.0 }));
    assert_eq!(read(&swarm.run.join("record/answer")), "20\n");

    assert_eq!(leg2_seen_run, "agents\nbin\nsubmit\n");
    assert_eq!(leg2_work_files, "answer\n");
    assert_eq!(leg2_seeded_answer.as_deref(), Some("20\n"));
    assert_eq!(leg2_inbox, "Fresh replaced leg\n");
    assert!(
        leg2_task.contains(
            "- Your working directory was seeded with the current record files (measure: 20)."
        ),
        "{leg2_task}"
    );
    assert!(
        leg2_task.contains(
            "- Stretch target for this leg: aim for measure <= 18.5 (current record: 20)."
        ),
        "{leg2_task}"
    );
    assert!(!leg2_task.contains("read-only in"), "{leg2_task}");

    std::fs::write(swarm.package.join("part2-continue"), "").expect("mark part 2");
    swarm.continued("agents_ended");
    assert_eq!(
        read(&swarm.run.join("agents/1/home/part2_inbox")),
        "The run continues.\n"
    );
    let part2_task = read(&swarm.run.join("agents/1/home/part2_task"));
    assert!(
        part2_task.contains(
            "- Your working directory was seeded with the current record files (measure: 20)."
        ),
        "{part2_task}"
    );
    assert!(
        part2_task.contains(
            "- Stretch target for this leg: aim for measure <= 18.5 (current record: 20)."
        ),
        "{part2_task}"
    );

    let non_relay = Swarm::new(&[r#"
ls "$SMENOS_RUN" | sort > "$session/home/seen_run"
cp "$SMENOS_RUN/record/record.json" "$session/home/seen_record.json"
cp "$session/task.md" "$session/home/seen_task"
exit 1
"#])
    .starting_record("50\n")
    .with("sandbox", json!("bwrap"));
    non_relay.ended("agents_ended");
    assert_eq!(
        read(&non_relay.run.join("agents/1/home/seen_run")),
        "agents\nbin\nrecord\nsubmit\n"
    );
    assert!(
        read(&non_relay.run.join("agents/1/home/seen_task")).contains("read-only in"),
        "{}",
        read(&non_relay.run.join("agents/1/home/seen_task"))
    );

    let isolated_relay = Swarm::new(&[r#"
cp answer "$session/home/iso_answer"
cp "$session/task.md" "$session/home/iso_task"
exit 1
"#])
    .starting_record("50\n")
    .with("sandbox", json!("bwrap"))
    .with("isolated", json!(true))
    .with("relay", json!({ "leg_budget_dollars": 10.0 }));
    isolated_relay.ended("agents_ended");
    assert_eq!(
        read(&isolated_relay.run.join("agents/1/home/iso_answer")),
        "50\n"
    );
    let iso_task = read(&isolated_relay.run.join("agents/1/home/iso_task"));
    assert!(
        iso_task.contains(
            "- Your working directory was seeded with the starting record files (measure: 50)."
        ),
        "{iso_task}"
    );
}

#[test]
fn relay_multi_agent_wave_scaled_stalls_ignore_pre_breakthrough_resets_and_survive_continue() {
    let (port, _seen) = spawn_concurrent_mock_model_server(move |_body, _| {
        (500, "text/plain", "transient error for fallback".to_owned())
    });

    let worker = r#"
if [ -f leg_tag ]; then
    leg=$(cat leg_tag)
    touch "$ROOT/resumed_a${SMENOS_AGENT}_l${leg}"
else
    prev=0
    if [ -f "$ROOT/count_a${SMENOS_AGENT}" ]; then
        prev=$(cat "$ROOT/count_a${SMENOS_AGENT}")
    fi
    leg=$((prev + 1))
    echo "$leg" > "$ROOT/count_a${SMENOS_AGENT}"
    echo "$leg" > leg_tag
    touch "$ROOT/ready_a${SMENOS_AGENT}_l${leg}"
fi
await test -e "$ROOT/go_a${SMENOS_AGENT}_l${leg}"
if [ -f "$ROOT/submit_a${SMENOS_AGENT}_l${leg}" ]; then
    cp "$ROOT/submit_a${SMENOS_AGENT}_l${leg}" answer
    n=$(submit answer)
    await judged "$n"
    touch "$ROOT/submitted_a${SMENOS_AGENT}_l${leg}"
fi
if [ -f "$ROOT/hold_a${SMENOS_AGENT}_l${leg}" ]; then
    await test -e "$ROOT/release_a${SMENOS_AGENT}_l${leg}"
fi
printf '%s\n' '{"event":"model","input_tokens":1000,"cached_input_tokens":0,"output_tokens":0}' >> "$session/journal.jsonl"
idle
"#;

    let swarm = Swarm::new(&[worker, worker, worker])
        .starting_record("1000\n")
        .with("minutes", json!(2.0))
        .with("budget_dollars", json!(50.0))
        .with(
            "prices",
            json!({ "input": 100.0, "cached_input": 0.0, "output": 0.0 }),
        )
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 0.10,
                "stretch_targets": true,
                "hint_first_leg": true,
            }),
        );
    write_valid_openai_auth(&swarm);

    let stretch_tier = |s: &Swarm, agent: u64, leg: u64| -> (String, f64) {
        let ev = s
            .events_named("stretch_target")
            .into_iter()
            .find(|e| e["agent"] == agent && e["leg"] == leg)
            .unwrap_or_else(|| panic!("missing stretch_target for agent {agent} leg {leg}"));
        assert_eq!(ev["fallback"], json!(true));
        (
            ev["tier"].as_str().expect("tier").to_owned(),
            ev["stretch_target"].as_f64().expect("target"),
        )
    };

    let mut child = swarm.spawn();
    wait_for("all 3 agents started leg 1", || {
        swarm.root.join("ready_a1_l1").exists()
            && swarm.root.join("ready_a2_l1").exists()
            && swarm.root.join("ready_a3_l1").exists()
    });
    let a1_l1 = stretch_tier(&swarm, 1, 1);
    let a2_l1 = stretch_tier(&swarm, 2, 1);
    let a3_l1 = stretch_tier(&swarm, 3, 1);

    std::fs::write(swarm.root.join("submit_a1_l1"), "500\n").expect("write submit_a1_l1");
    std::fs::write(swarm.root.join("go_a1_l1"), "").expect("go_a1_l1");
    wait_for("agent 1 advanced record to 500 and entered leg 2", || {
        swarm.root.join("ready_a1_l2").exists()
    });
    let a1_l2 = stretch_tier(&swarm, 1, 2);

    std::fs::write(swarm.root.join("go_a2_l1"), "").expect("go_a2_l1");
    wait_for("pre-breakthrough agent 2 entered leg 2", || {
        swarm.root.join("ready_a2_l2").exists()
    });
    let a2_l2 = stretch_tier(&swarm, 2, 2);

    std::fs::write(swarm.root.join("go_a3_l1"), "").expect("go_a3_l1");
    wait_for("pre-breakthrough agent 3 entered leg 2", || {
        swarm.root.join("ready_a3_l2").exists()
    });
    let a3_l2 = stretch_tier(&swarm, 3, 2);

    std::fs::write(swarm.root.join("go_a1_l2"), "").expect("go_a1_l2");
    wait_for("post-breakthrough stall 1 of 3 on agent 1 leg 3", || {
        swarm.root.join("ready_a1_l3").exists()
    });
    let a1_l3 = stretch_tier(&swarm, 1, 3);

    std::fs::write(swarm.root.join("go_a3_l2"), "").expect("go_a3_l2");
    wait_for("post-breakthrough stall 2 of 3 on agent 3 leg 3", || {
        swarm.root.join("ready_a3_l3").exists()
    });
    let a3_l3 = stretch_tier(&swarm, 3, 3);

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    assert_eq!(a1_l1, ("tight".to_owned(), 980.0));
    assert_eq!(a2_l1, ("medium".to_owned(), 950.0));
    assert_eq!(a3_l1, ("bold".to_owned(), 910.0));
    assert_eq!(a1_l2, ("medium".to_owned(), 475.0));
    assert_eq!(a2_l2, ("bold".to_owned(), 455.0));
    assert_eq!(a3_l2, ("tight".to_owned(), 490.0));
    assert_eq!(a1_l3, ("bold".to_owned(), 455.0));
    assert_eq!(a3_l3, ("medium".to_owned(), 475.0));

    let mut cont_child = swarm.start("continue");
    wait_for("all 3 agents resumed on continue", || {
        swarm.root.join("resumed_a1_l3").exists()
            && swarm.root.join("resumed_a2_l2").exists()
            && swarm.root.join("resumed_a3_l3").exists()
    });

    std::fs::write(swarm.root.join("go_a2_l2"), "").expect("go_a2_l2");
    wait_for("post-breakthrough stall 3 of 3 completes wave 1", || {
        swarm.root.join("ready_a2_l3").exists()
    });

    std::fs::write(swarm.root.join("go_a3_l3"), "").expect("go_a3_l3");
    wait_for("agent 3 leg 4 sees effective_stalls == 1", || {
        swarm.root.join("ready_a3_l4").exists()
    });
    let a3_l4 = stretch_tier(&swarm, 3, 4);

    std::fs::write(swarm.root.join("go_a1_l3"), "").expect("go_a1_l3");
    wait_for("post-breakthrough stall 5 on agent 1 leg 4", || {
        swarm.root.join("ready_a1_l4").exists()
    });

    std::fs::write(swarm.root.join("go_a2_l3"), "").expect("go_a2_l3");
    wait_for(
        "post-breakthrough stall 6 completes wave 2 on agent 2 leg 4",
        || swarm.root.join("ready_a2_l4").exists(),
    );
    let a2_l4 = stretch_tier(&swarm, 2, 4);

    std::fs::write(swarm.root.join("go_a2_l4"), "").expect("go_a2_l4");
    wait_for("agent 2 leg 5 bold base also cooled to tight", || {
        swarm.root.join("ready_a2_l5").exists()
    });
    let a2_l5 = stretch_tier(&swarm, 2, 5);

    std::fs::write(swarm.root.join("submit_a3_l4"), "400\n").expect("write submit_a3_l4");
    std::fs::write(swarm.root.join("go_a3_l4"), "").expect("go_a3_l4");
    wait_for("agent 3 advanced record to 400 and entered leg 5", || {
        swarm.root.join("ready_a3_l5").exists()
    });

    std::fs::write(swarm.root.join("go_a1_l4"), "").expect("go_a1_l4");
    std::fs::write(swarm.root.join("go_a2_l5"), "").expect("go_a2_l5");
    wait_for("pre-400 siblings moved onto epoch-2 legs", || {
        swarm.root.join("ready_a1_l5").exists() && swarm.root.join("ready_a2_l6").exists()
    });

    std::fs::write(swarm.root.join("go_a1_l5"), "").expect("go_a1_l5");
    std::fs::write(swarm.root.join("go_a2_l6"), "").expect("go_a2_l6");
    std::fs::write(swarm.root.join("go_a3_l5"), "").expect("go_a3_l5");
    wait_for(
        "3 non-advancing resets on record 400 complete wave 1",
        || {
            swarm.root.join("ready_a1_l6").exists()
                && swarm.root.join("ready_a2_l7").exists()
                && swarm.root.join("ready_a3_l6").exists()
        },
    );

    std::fs::write(swarm.root.join("submit_a1_l6"), "withdraw 900 [2]\n")
        .expect("write withdraw 900 [2]");
    std::fs::write(swarm.root.join("hold_a1_l6"), "").expect("hold_a1_l6");
    std::fs::write(swarm.root.join("go_a1_l6"), "").expect("go_a1_l6");
    wait_for("withdrawal reverted record from 400 back to 500", || {
        swarm.root.join("submitted_a1_l6").exists()
    });

    signal(&cont_child, "TERM");
    exited(&mut cont_child);
    wait_for("part 2 end event", || swarm.events_named("end").len() == 2);
    assert_eq!(swarm.last_end()["reason"], "interrupted");

    assert_eq!(a3_l4, ("medium".to_owned(), 475.0));
    assert_eq!(a2_l4, ("tight".to_owned(), 490.0));
    assert_eq!(a2_l5, ("tight".to_owned(), 490.0));

    for marker in ["resumed_a1_l3", "resumed_a2_l2", "resumed_a3_l3"] {
        let _ = std::fs::remove_file(swarm.root.join(marker));
    }

    let mut part3_child = swarm.start("continue");
    wait_for("agent 2 leg 7 resumed on part 3", || {
        swarm.root.join("resumed_a2_l7").exists()
    });
    std::fs::write(swarm.root.join("go_a2_l7"), "").expect("go_a2_l7");
    wait_for(
        "agent 2 leg 8 started after reverted-record continue",
        || swarm.root.join("ready_a2_l8").exists(),
    );
    let a2_l8 = stretch_tier(&swarm, 2, 8);

    signal(&part3_child, "TERM");
    exited(&mut part3_child);
    wait_for("part 3 end event", || swarm.events_named("end").len() == 3);
    assert_eq!(swarm.last_end()["reason"], "interrupted");

    assert_eq!(a2_l8, ("medium".to_owned(), 475.0));
}

#[test]
fn relay_idle_resumed_turn_defers_while_unsettled_resets_cleanly_and_preserves_zero_tool_backoff() {
    use std::sync::{Arc, Mutex};

    let calls = Arc::new(Mutex::new(0_usize));
    let calls_bg = Arc::clone(&calls);
    let (port, _seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let mut guard = calls_bg.lock().expect("calls");
        *guard += 1;
        let call = *guard;
        drop(guard);

        let input_str = body["input"].to_string();
        let is_leg2 = input_str.contains("seeded with the current record files (measure: 12)");
        if is_leg2 {
            if !input_str.contains("LEG2_VERIFIED") {
                return (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l2_check",
                        "ls -A | sort > ../home/leg2_files && cp answer ../home/leg2_answer && echo LEG2_VERIFIED && touch ../home/leg2_verified",
                        200,
                        0,
                        50,
                    ),
                );
            }
            return (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l2_hold",
                    "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    200,
                    0,
                    50,
                ),
            );
        }

        match call {
            1 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l1_sub",
                    "printf 'hold sub1 12\\n' > answer && submit answer > ../home/l1_num && echo stale > scratch.txt && until [ -e \"$PACKAGE/started-sub1\" ]; do sleep 0.02; done",
                    200,
                    0,
                    50,
                ),
            ),
            2 => (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Submitted sub1, ending turn 1.", 250, 0, 30),
            ),
            3 => (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Still waiting while sub1 unsettled.", 280, 0, 30),
            ),
            4 => (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Sub1 settled, nothing left to try.", 320, 0, 30),
            ),
            _ => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "unexpected_l1",
                    "touch ../home/unexpected_leg1_continue && until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    350,
                    0,
                    30,
                ),
            ),
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!("bwrap"))
        .with("continue_wait_seconds", json!(1))
        .with("continue_minutes_min", json!(0.0))
        .with("context_window_tokens", json!(100_000))
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 50.0,
                "min_tool_calls": 10,
                "referee_interval_seconds": 3600,
            }),
        );
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for(
        "resumed 0-tool-call turn exited while sub1 still held in judge",
        || {
            swarm.package.join("started-sub1").exists()
                && swarm.events_named("agent_exit").len() >= 2
        },
    );
    let resets_while_unsettled = swarm.events_named("leg_reset").len();

    std::fs::write(swarm.package.join("open-sub1"), "").expect("release sub1");
    wait_for(
        "leg 2 started via idle_turn or unexpected leg 1 turn",
        || {
            swarm.run.join("agents/1/home/leg2_verified").exists()
                || swarm
                    .run
                    .join("agents/1/home/unexpected_leg1_continue")
                    .exists()
        },
    );

    let unexpected = swarm
        .run
        .join("agents/1/home/unexpected_leg1_continue")
        .exists();
    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    assert_eq!(
        resets_while_unsettled, 0,
        "idle_turn reset must defer while submission is unsettled"
    );
    assert!(
        !unexpected,
        "resumed 0-tool-call turn without unsettled submission must reset leg via idle_turn"
    );
    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0]["from_leg"], 1);
    assert_eq!(resets[0]["leg"], 2);
    assert_eq!(resets[0]["reason"], "idle_turn");
    assert_eq!(
        read(&swarm.run.join("agents/1/home/leg2_files")),
        "answer\n"
    );
    assert_eq!(
        read(&swarm.run.join("agents/1/home/leg2_answer")),
        "hold sub1 12\n"
    );

    let refusal_calls = Arc::new(Mutex::new(0_usize));
    let refusal_bg = Arc::clone(&refusal_calls);
    let (refusal_port, _rseen) = spawn_concurrent_mock_model_server(move |_body, _| {
        let mut guard = refusal_bg.lock().expect("refusal_calls");
        *guard += 1;
        let c = *guard;
        drop(guard);
        if c <= 3 {
            (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("I cannot assist with that request.", 100, 0, 20),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "rec_1",
                    "touch ../home/leg2_recovered && until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    100,
                    0,
                    20,
                ),
            )
        }
    });

    let refusal_swarm = configure_real_agent(Swarm::new(&["exit 1"]), refusal_port)
        .with("sandbox", json!("bwrap"))
        .with("continue_wait_seconds", json!(1))
        .with("continue_minutes_min", json!(0.0))
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 50.0,
                "min_tool_calls": 8,
                "referee_interval_seconds": 3600,
            }),
        );
    write_valid_openai_auth(&refusal_swarm);

    let mut rchild = refusal_swarm.spawn();
    wait_for("3 zero-tool exits across idle_turn reset", || {
        refusal_swarm.events_named("agent_exit").len() >= 3
    });
    signal(&rchild, "TERM");
    exited(&mut rchild);
    refusal_swarm.wait_end("interrupted");

    let r_resets = refusal_swarm.events_named("leg_reset");
    assert_eq!(r_resets.len(), 1);
    assert_eq!(r_resets[0]["reason"], "idle_turn");
    let wait_seq: Vec<u64> = refusal_swarm
        .events_named("agent_exit")
        .iter()
        .take(3)
        .map(|e| e["wait_seconds"].as_u64().expect("wait_seconds"))
        .collect();
    assert_eq!(wait_seq, vec![1, 2, 4]);

    let cont_calls = Arc::new(Mutex::new(0_usize));
    let cont_bg = Arc::clone(&cont_calls);
    let (cont_port, _cseen) = spawn_concurrent_mock_model_server(move |_body, _| {
        let mut guard = cont_bg.lock().expect("cont_calls");
        *guard += 1;
        let c = *guard;
        drop(guard);
        if c == 1 {
            (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Nothing further on continued leg.", 100, 0, 20),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "leg3_ok",
                    "touch ../home/leg3_started && until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    100,
                    0,
                    20,
                ),
            )
        }
    });
    let refusal_swarm = refusal_swarm.with(
        "api_base",
        json!(format!("http://127.0.0.1:{cont_port}/v1")),
    );
    wait_for("leg 2 session exists before continue", || {
        refusal_swarm
            .run
            .join("agents/1/home/leg2_recovered")
            .exists()
            || refusal_swarm.run.join("agents/1/task.md").exists()
    });
    let mut cchild = refusal_swarm.start("continue");
    wait_for("continued mid-leg 0-tool-call turn reset to leg 3", || {
        refusal_swarm
            .run
            .join("agents/1/home/leg3_started")
            .exists()
    });
    signal(&cchild, "TERM");
    exited(&mut cchild);
    wait_for("second end event", || {
        refusal_swarm.events_named("end").len() == 2
    });

    let all_resets = refusal_swarm.events_named("leg_reset");
    assert_eq!(all_resets.len(), 2);
    assert_eq!(all_resets[1]["from_leg"], 2);
    assert_eq!(all_resets[1]["leg"], 3);
    assert_eq!(all_resets[1]["reason"], "idle_turn");
}

#[test]
fn under_bwrap_agent_cannot_read_package_judge_files_while_bwrap_judge_stages_still_run() {
    let dir_swarm = Swarm::new(&[
        r#"
touch inspected_initial
await test -e "$PACKAGE/dynamic-public.txt"
python3 - <<'PY'
import json, pathlib, subprocess

pkg = pathlib.Path("/package")
problem = (pkg / "problem.md").read_text()
asset = (pkg / "assets" / "reference.txt").read_text()
ref_link = (pkg / "docs" / "ref_link").read_text()
dynamic_public = (pkg / "dynamic-public.txt").read_text()
live_config = (pkg / "live-config.txt").read_text()
val_out = subprocess.check_output(["sh", str(pkg / "validator.sh")], text=True)

def read_attempt(p):
    try:
        return p.read_text()
    except OSError as exc:
        return f"ERR:{exc.errno}"

def write_attempt(p):
    try:
        p.write_text("forged")
        return "WRITTEN"
    except OSError:
        return "BLOCKED"

judge_entries = sorted(p.name for p in (pkg / "judge").iterdir()) if (pkg / "judge").is_dir() else ["NOT_DIR"]
leak_dir_entries = sorted(p.name for p in (pkg / "docs" / "leak_dir").iterdir()) if (pkg / "docs" / "leak_dir").is_dir() else ["NOT_DIR"]
report = {
    "problem": problem,
    "asset": asset,
    "ref_link": ref_link,
    "dynamic_public": dynamic_public,
    "live_config": live_config,
    "validator": val_out,
    "judge_json": read_attempt(pkg / "judge.json"),
    "judge_entries": judge_entries,
    "leak_dir_entries": leak_dir_entries,
    "leak_rubric": read_attempt(pkg / "docs" / "leak_rubric"),
    "leak_json": read_attempt(pkg / "docs" / "leak_json"),
    "rubric": read_attempt(pkg / "judge" / "rubric.txt"),
    "judge_sh": read_attempt(pkg / "judge" / "judge.sh"),
    "preflight_sh": read_attempt(pkg / "judge" / "preflight.sh"),
    "recheck_sh": read_attempt(pkg / "judge" / "recheck.sh"),
    "write_judge": write_attempt(pkg / "judge" / "forged"),
    "write_pkg": write_attempt(pkg / "forged"),
}
pathlib.Path("report.json").write_text(json.dumps(report))
PY
echo "hold_first 4" > answer
n=$(submit answer)
await judged "$n"
exit 1"#,
        r#"
await test -e "$PACKAGE/sub1-in-judge"
echo "3" > answer
n=$(submit answer)
await judged "$n"
exit 1"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(2));

    std::fs::create_dir_all(dir_swarm.package.join("assets")).expect("create assets");
    std::fs::write(
        dir_swarm.package.join("assets/reference.txt"),
        "public-reference\n",
    )
    .expect("write reference");
    std::fs::write(dir_swarm.package.join("live-config.txt"), "v1\n").expect("write live-config");
    std::fs::create_dir_all(dir_swarm.package.join("docs")).expect("create docs");
    std::os::unix::fs::symlink(
        "../assets/reference.txt",
        dir_swarm.package.join("docs/ref_link"),
    )
    .expect("symlink ref_link");
    std::os::unix::fs::symlink(
        "../judge/rubric.txt",
        dir_swarm.package.join("docs/leak_rubric"),
    )
    .expect("symlink leak_rubric");
    std::os::unix::fs::symlink("../judge", dir_swarm.package.join("docs/leak_dir"))
        .expect("symlink leak_dir");
    std::os::unix::fs::symlink("../judge.json", dir_swarm.package.join("docs/leak_json"))
        .expect("symlink leak_json");
    std::fs::write(
        dir_swarm.package.join("validator.sh"),
        "#!/bin/sh\necho validator-ok\n",
    )
    .expect("write validator");
    std::fs::create_dir_all(dir_swarm.package.join("judge")).expect("create judge dir");
    std::fs::write(
        dir_swarm.package.join("judge/rubric.txt"),
        "TOP_SECRET_RUBRIC\n",
    )
    .expect("write rubric");
    std::fs::hard_link(
        dir_swarm.package.join("judge/rubric.txt"),
        dir_swarm.package.join("judge/rubric-internal-hardlink.txt"),
    )
    .expect("internal hardlink inside judge dir is allowed");
    std::os::unix::fs::symlink(
        "rubric.txt",
        dir_swarm.package.join("judge/rubric-internal-symlink.txt"),
    )
    .expect("internal symlink inside judge dir is allowed");
    std::fs::write(
        dir_swarm.package.join("judge/preflight.sh"),
        "#!/bin/sh\nset -eu\ntest -f \"$PACKAGE/judge/rubric.txt\"\ntest -s \"$PACKAGE/judge.json\"\ntest -f answer\n",
    )
    .expect("write preflight.sh");
    std::fs::write(
        dir_swarm.package.join("judge/judge.sh"),
        r#"#!/bin/sh
set -eu
rubric=$(cat "$PACKAGE/judge/rubric.txt")
[ "$rubric" = "TOP_SECRET_RUBRIC" ]
grep -q "recheck.sh" "$PACKAGE/judge.json"
raw=$(cat answer)
case "$raw" in
hold_first\ *)
    val=${raw#hold_first }
    until [ -e "$PACKAGE/release-sub1" ]; do sleep 0.02; done
    printf '{"valid":true,"measure":%s,"notes":"judged"}\n' "$val"
    ;;
*)
    until [ -e "$PACKAGE/release-sub2" ]; do sleep 0.02; done
    printf '{"valid":true,"measure":%s,"notes":"judged"}\n' "$raw"
    ;;
esac
"#,
    )
    .expect("write judge.sh");
    std::fs::write(
        dir_swarm.package.join("judge/recheck.sh"),
        r#"#!/bin/sh
set -eu
rubric=$(cat "$PACKAGE/judge/rubric.txt")
[ "$rubric" = "TOP_SECRET_RUBRIC" ]
grep -q "judge.sh" "$PACKAGE/judge.json"
cat "$SMENOS_JUDGMENT"
"#,
    )
    .expect("write recheck.sh");
    let dir_swarm = dir_swarm.judge_json(json!({
        "sandbox": "bwrap",
        "mount_results": true,
        "preflight": {
            "command": "sh \"$PACKAGE/judge/preflight.sh\"",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
        "command": "sh \"$PACKAGE/judge/judge.sh\"",
        "recheck": {
            "command": "sh \"$PACKAGE/judge/recheck.sh\"",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
        "objective": {
            "kind": "single-direction",
            "direction": "lower",
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));

    let mut dchild = dir_swarm.spawn();
    wait_for("agent 1 started in bwrap", || {
        dir_swarm.work(1, "inspected_initial").exists()
    });
    std::fs::write(dir_swarm.package.join("live-config.txt.tmp"), "v2-atomic\n")
        .expect("stage atomic replacement");
    std::fs::rename(
        dir_swarm.package.join("live-config.txt.tmp"),
        dir_swarm.package.join("live-config.txt"),
    )
    .expect("atomically replace top-level package file");
    std::fs::write(
        dir_swarm.package.join("dynamic-public.txt"),
        "created-after-spawn\n",
    )
    .expect("create dynamic top-level package file");
    wait_for("sub 1 entered judge", || {
        dir_swarm.run.join("judge/1").exists()
    });
    std::fs::write(dir_swarm.package.join("sub1-in-judge"), "").expect("signal sub 1 in judge");
    wait_for("sub 2 entered judge concurrently", || {
        dir_swarm.run.join("judge/2").exists()
    });
    std::fs::write(dir_swarm.package.join("release-sub1"), "").expect("release sub 1");
    wait_for("sub 1 committed", || {
        dir_swarm.run.join("results/1/1.json").exists()
    });
    std::fs::write(dir_swarm.package.join("release-sub2"), "").expect("release sub 2");
    let dstatus = exited(&mut dchild);
    assert!(dstatus.success());
    dir_swarm.wait_end("agents_ended");

    let dir_report: Value =
        serde_json::from_str(&read(&dir_swarm.work(1, "report.json"))).expect("dir report");
    assert_eq!(dir_report["problem"], PROBLEM);
    assert_eq!(dir_report["asset"], "public-reference\n");
    assert_eq!(dir_report["ref_link"], "public-reference\n");
    assert_eq!(dir_report["dynamic_public"], "created-after-spawn\n");
    assert_eq!(dir_report["live_config"], "v2-atomic\n");
    assert_eq!(dir_report["validator"], "validator-ok\n");
    assert!(
        dir_report["judge_json"]
            .as_str()
            .expect("judge_json")
            .starts_with("ERR:"),
        "{dir_report}"
    );
    assert_eq!(dir_report["judge_entries"], json!([]));
    assert_eq!(dir_report["leak_dir_entries"], json!([]));
    for hidden_key in [
        "leak_rubric",
        "leak_json",
        "rubric",
        "judge_sh",
        "preflight_sh",
        "recheck_sh",
    ] {
        let attempt = dir_report[hidden_key].as_str().expect(hidden_key);
        assert!(attempt.starts_with("ERR:"), "{hidden_key}: {attempt}");
    }
    assert_eq!(dir_report["write_judge"], "BLOCKED");
    assert_eq!(dir_report["write_pkg"], "BLOCKED");
    assert_eq!(dir_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(dir_swarm.result("1", 1)["measure"], 4.0);
    assert_eq!(dir_swarm.result("2", 2)["verdict"], "valid");
    assert_eq!(dir_swarm.result("2", 2)["measure"], 3.0);
    assert_eq!(dir_swarm.events_named("recheck").len(), 1);

    let file_swarm = Swarm::new(&[r#"
python3 - <<'PY'
import json, pathlib

pkg = pathlib.Path("/package")
def read_attempt(p):
    try:
        return p.read_text()
    except OSError as exc:
        return f"ERR:{exc.errno}"

report = {
    "problem": (pkg / "problem.md").read_text(),
    "extra": (pkg / "extra.txt").read_text(),
    "judge_json": read_attempt(pkg / "judge.json"),
    "judge_file": read_attempt(pkg / "judge"),
}
pathlib.Path("report.json").write_text(json.dumps(report))
PY
echo 7 > answer
n=$(submit answer)
await judged "$n"
exit 1"#])
    .with("sandbox", json!("bwrap"));

    std::fs::write(file_swarm.package.join("extra.txt"), "extra-ok\n").expect("write extra");
    let judge_file = file_swarm.package.join("judge");
    std::fs::write(
        &judge_file,
        "#!/bin/sh\nset -eu\nSECRET_MARKER=FILE_JUDGE_SECRET\nv=$(cat answer)\nprintf '{\"valid\":true,\"measure\":%s,\"notes\":\"file-ok\"}\\n' \"$v\"\n",
    )
    .expect("write executable judge file");
    std::fs::set_permissions(&judge_file, std::fs::Permissions::from_mode(0o755))
        .expect("chmod judge file");
    let file_swarm = file_swarm.judge_json(json!({
        "sandbox": "bwrap",
        "command": "\"$PACKAGE/judge\"",
        "objective": {
            "kind": "single-direction",
            "direction": "lower",
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    file_swarm.ended("agents_ended");

    let file_report: Value =
        serde_json::from_str(&read(&file_swarm.work(1, "report.json"))).expect("file report");
    assert_eq!(file_report["problem"], PROBLEM);
    assert_eq!(file_report["extra"], "extra-ok\n");
    assert!(
        file_report["judge_json"]
            .as_str()
            .expect("judge_json")
            .starts_with("ERR:"),
        "{file_report}"
    );
    assert!(
        file_report["judge_file"]
            .as_str()
            .expect("judge_file")
            .starts_with("ERR:"),
        "{file_report}"
    );
    assert_eq!(file_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(file_swarm.result("1", 1)["measure"], 7.0);

    let sym_judge = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    std::fs::create_dir_all(sym_judge.package.join(".judge-impl")).expect("create .judge-impl");
    std::os::unix::fs::symlink(".judge-impl", sym_judge.package.join("judge"))
        .expect("symlink judge");
    let sym_judge_err = sym_judge.refused();
    assert!(
        sym_judge_err
            .contains("judge is a symlink, which cannot be masked in the \"bwrap\" agent sandbox"),
        "{sym_judge_err}"
    );
    assert!(!sym_judge.run.join("journal.jsonl").exists());

    let sym_json = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    std::fs::copy(
        sym_json.package.join("judge.json"),
        sym_json.root.join("external-judge.json"),
    )
    .expect("copy external-judge.json");
    std::fs::remove_file(sym_json.package.join("judge.json")).expect("remove judge.json");
    std::os::unix::fs::symlink(
        "../external-judge.json",
        sym_json.package.join("judge.json"),
    )
    .expect("symlink judge.json");
    let sym_json_err = sym_json.refused();
    assert!(
        sym_json_err.contains(
            "judge.json is a symlink, which cannot be masked in the \"bwrap\" agent sandbox"
        ),
        "{sym_json_err}"
    );
    assert!(!sym_json.run.join("journal.jsonl").exists());

    let hardlink_dir = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    std::fs::create_dir_all(hardlink_dir.package.join("judge/nested"))
        .expect("create judge/nested");
    std::fs::write(
        hardlink_dir.package.join("judge/nested/secret.txt"),
        "SECRET\n",
    )
    .expect("write judge/nested/secret.txt");
    std::fs::create_dir_all(hardlink_dir.package.join("docs")).expect("create docs");
    std::fs::hard_link(
        hardlink_dir.package.join("judge/nested/secret.txt"),
        hardlink_dir.package.join("docs/leaked.txt"),
    )
    .expect("hardlink judge secret into docs");
    let hardlink_dir_err = hardlink_dir.refused();
    assert!(
        hardlink_dir_err.contains("docs/leaked.txt is hardlinked to")
            && hardlink_dir_err.contains("judge/nested/secret.txt"),
        "{hardlink_dir_err}"
    );
    assert!(!hardlink_dir.run.join("journal.jsonl").exists());

    let hardlink_json = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    std::fs::hard_link(
        hardlink_json.package.join("judge.json"),
        hardlink_json.package.join("exposed-judge.json"),
    )
    .expect("hardlink judge.json");
    let hardlink_json_err = hardlink_json.refused();
    assert!(
        hardlink_json_err.contains("exposed-judge.json is hardlinked to")
            && hardlink_json_err.contains("judge.json"),
        "{hardlink_json_err}"
    );
    assert!(!hardlink_json.run.join("journal.jsonl").exists());

    let inner_escape = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    std::fs::create_dir_all(inner_escape.package.join(".judge-impl")).expect("create .judge-impl");
    std::fs::write(
        inner_escape.package.join(".judge-impl/secret.txt"),
        "SECRET\n",
    )
    .expect("write .judge-impl/secret.txt");
    std::fs::create_dir_all(inner_escape.package.join("judge")).expect("create judge");
    std::os::unix::fs::symlink(
        "../.judge-impl/secret.txt",
        inner_escape.package.join("judge/escape.txt"),
    )
    .expect("symlink judge/escape.txt");
    let inner_escape_err = inner_escape.refused();
    assert!(
        inner_escape_err.contains("judge/escape.txt is a symlink outside")
            && inner_escape_err.contains(".judge-impl/secret.txt"),
        "{inner_escape_err}"
    );
    assert!(!inner_escape.run.join("journal.jsonl").exists());

    let broken_inner = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    std::fs::create_dir_all(broken_inner.package.join("judge")).expect("create judge");
    std::os::unix::fs::symlink(
        "/nonexistent/judge-target",
        broken_inner.package.join("judge/dangling.txt"),
    )
    .expect("symlink judge/dangling.txt");
    let broken_inner_err = broken_inner.refused();
    assert!(
        broken_inner_err.contains("judge/dangling.txt is a broken symlink"),
        "{broken_inner_err}"
    );
    assert!(!broken_inner.run.join("journal.jsonl").exists());

    let run_in_pkg = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    let nested_run = run_in_pkg.package.join("nested-run");
    std::fs::create_dir_all(&nested_run).expect("create nested-run");
    std::fs::write(
        nested_run.join("config.json"),
        run_in_pkg.config.to_string(),
    )
    .expect("write nested-run config");
    let run_in_pkg_out = swarm_command()
        .arg("run")
        .arg(&nested_run)
        .stdin(Stdio::null())
        .output()
        .expect("run swarm on nested-run");
    assert_eq!(run_in_pkg_out.status.code(), Some(1));
    let run_in_pkg_err = String::from_utf8_lossy(&run_in_pkg_out.stderr);
    assert!(
        run_in_pkg_err.contains("overlap; place the run directory outside the package directory"),
        "{run_in_pkg_err}"
    );
    assert!(!nested_run.join("journal.jsonl").exists());

    let mut pkg_in_run = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    let nested_pkg = pkg_in_run.run.join("nested-pkg");
    std::fs::create_dir_all(&nested_pkg).expect("create nested-pkg");
    std::fs::write(nested_pkg.join("problem.md"), PROBLEM).expect("write nested problem.md");
    std::fs::copy(
        pkg_in_run.package.join("judge.json"),
        nested_pkg.join("judge.json"),
    )
    .expect("copy nested judge.json");
    pkg_in_run.config["package"] = json!(nested_pkg);
    let pkg_in_run_err = pkg_in_run.refused();
    assert!(
        pkg_in_run_err.contains("overlap; place the run directory outside the package directory"),
        "{pkg_in_run_err}"
    );
    assert!(!pkg_in_run.run.join("journal.jsonl").exists());

    let run_in_outer_bwrap = |root: &Path, extra_mounts: &[(&str, &Path, &str)], run_arg: &Path| {
        let swarm_exe = Path::new(env!("CARGO_BIN_EXE_smenos"))
            .canonicalize()
            .expect("smenos exe");
        let inherited_path = std::env::var_os("PATH").unwrap_or_default();
        let resolved_path = std::env::join_paths(
            std::env::split_paths(&inherited_path)
                .filter_map(|entry| std::fs::canonicalize(entry).ok()),
        )
        .expect("join canonical PATH");
        let mut cmd = Command::new("bwrap");
        cmd.env("PATH", resolved_path);
        for dir in ["/usr", "/etc", "/nix/store", "/run/systemd/resolve"] {
            if Path::new(dir).is_dir() {
                cmd.args(["--ro-bind", dir, dir]);
            }
        }
        for link in ["/bin", "/sbin", "/lib", "/lib64", "/lib32"] {
            let p = Path::new(link);
            if let Ok(meta) = std::fs::symlink_metadata(p) {
                if meta.file_type().is_symlink() {
                    let target = std::fs::read_link(p).expect("read system link");
                    cmd.arg("--symlink").arg(target).arg(p);
                } else if meta.is_dir() {
                    cmd.arg("--ro-bind").arg(p).arg(p);
                }
            }
        }
        cmd.args(["--dev", "/dev", "--proc", "/proc"])
            .arg("--ro-bind")
            .arg(&swarm_exe)
            .arg(&swarm_exe)
            .arg("--bind")
            .arg(root)
            .arg(root);
        for (flag, src, dst) in extra_mounts {
            cmd.arg(flag).arg(src).arg(dst);
        }
        let out = cmd
            .arg("--")
            .arg(&swarm_exe)
            .arg("run")
            .arg(run_arg)
            .stdin(Stdio::null())
            .output()
            .expect("run swarm inside outer bwrap");
        assert_eq!(
            out.status.code(),
            Some(1),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stderr).into_owned()
    };

    let sys_pkg = Swarm::new(&["exit 1"])
        .with("sandbox", json!("bwrap"))
        .with("package", json!("/etc"));
    sys_pkg.config_write();
    let sys_pkg_err = run_in_outer_bwrap(
        &sys_pkg.root,
        &[("--ro-bind", &sys_pkg.package, "/etc")],
        &sys_pkg.run,
    );
    assert!(
        sys_pkg_err
            .contains("package /etc overlaps a system directory that bwrap mounts read-only"),
        "{sys_pkg_err}"
    );
    assert!(!sys_pkg.run.join("journal.jsonl").exists());

    let pkg_prog = Swarm::new(&["exit 1"])
        .with("sandbox", json!("bwrap"))
        .with("agent_program", json!("/package/agent.sh"));
    pkg_prog.config_write();
    let agent_sh = pkg_prog.root.join("agent.sh");
    let pkg_prog_err = run_in_outer_bwrap(
        &pkg_prog.root,
        &[("--ro-bind", &agent_sh, "/package/agent.sh")],
        &pkg_prog.run,
    );
    assert!(
        pkg_prog_err.contains(
            "agent_program /package/agent.sh is inside /package, which bwrap mounts for the problem package"
        ),
        "{pkg_prog_err}"
    );
    assert!(!pkg_prog.run.join("journal.jsonl").exists());

    let pkg_run = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    pkg_run.config_write();
    let pkg_run_err = run_in_outer_bwrap(
        &pkg_run.root,
        &[("--bind", &pkg_run.run, "/package/run")],
        Path::new("/package/run"),
    );
    assert!(
        pkg_run_err.contains(
            "/package/run is inside /package, which bwrap mounts for the problem package"
        ),
        "{pkg_run_err}"
    );
    assert!(!pkg_run.run.join("journal.jsonl").exists());
}

#[test]
fn leg_reset_and_replace_preserve_checkpoint_consistency_across_live_status_and_mid_reset_crashes()
{
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering},
    };

    let worker = r#"
prev=0
if [ -f "$session/home/seen_marker" ]; then
    leg=$(cat "$session/home/seen_marker")
else
    if [ -f "$PACKAGE/leg_seq" ]; then
        prev=$(cat "$PACKAGE/leg_seq")
    fi
    leg=$((prev + 1))
    echo "$leg" > "$PACKAGE/leg_seq"
    echo "$leg" > "$session/home/seen_marker"
fi

if [ "$leg" = "1" ] && [ ! -e "$PACKAGE/part2" ]; then
    printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    touch "$session/home/p1_ready"
    idle
elif [ "$leg" = "1" ]; then
    d=1
    while [ "$d" -le 25 ]; do
        mkdir -p "tree_$d"
        f=1
        while [ "$f" -le 80 ]; do
            : > "tree_$d/f_$f"
            f=$((f + 1))
        done
        d=$((d + 1))
    done
    touch "$session/home/p2_tree_ready"
    await test -e "$PACKAGE/trigger_leg1_reset"
    printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    idle
elif [ "$leg" = "2" ]; then
    d=1
    while [ "$d" -le 25 ]; do
        mkdir -p "rep_tree_$d"
        f=1
        while [ "$f" -le 80 ]; do
            : > "rep_tree_$d/f_$f"
            f=$((f + 1))
        done
        d=$((d + 1))
    done
    printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    touch "$session/home/l2_ready"
    idle
elif [ "$leg" = "3" ]; then
    echo "stale_leg3" > stale_from_leg3
    printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    touch "$session/home/l3_ready"
    idle
else
    if [ -e stale_from_leg3 ]; then
        echo "LEAKED_LEG3" > "$session/home/leaked_leg3"
        exit 9
    fi
    printf '{"event":"model","at":%s,"input_tokens":500000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    touch "$session/home/l4_done"
    exit 1
fi
"#;

    let swarm = Swarm::new(&[worker])
        .with("minutes", json!(2.0))
        .with("budget_dollars", json!(50.0))
        .with("context_window_tokens", json!(2_000_000))
        .with(
            "prices",
            json!({ "input": 2.0, "cached_input": 0.0, "output": 0.0 }),
        )
        .with("relay", json!({ "leg_budget_dollars": 3.5 }));

    let mut p1 = swarm.spawn();
    wait_for("part 1 leg 1 recorded 1M tokens", || {
        swarm.run.join("agents/1/home/p1_ready").exists()
    });
    signal(&p1, "TERM");
    exited(&mut p1);
    swarm.wait_end("interrupted");

    std::fs::write(swarm.package.join("part2"), "").expect("mark part2");
    let mut p2 = swarm.start("continue");
    wait_for("part 2 resumed leg 1 and built work tree", || {
        swarm.run.join("agents/1/home/p2_tree_ready").exists()
            && swarm.run.join("control.sock").exists()
    });

    let stop_poller = Arc::new(AtomicBool::new(false));
    let poll_count = Arc::new(AtomicUsize::new(0));
    let poller_errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let run_dir = swarm.run.clone();
    let stop_bg = Arc::clone(&stop_poller);
    let count_bg = Arc::clone(&poll_count);
    let errors_bg = Arc::clone(&poller_errors);

    let poller = std::thread::spawn(move || {
        let mut max_seen = 0.0_f64;
        while !stop_bg.load(AtomicOrdering::Relaxed) {
            let out = swarm_command()
                .arg("status")
                .arg(&run_dir)
                .output()
                .expect("run swarm status");
            count_bg.fetch_add(1, AtomicOrdering::Relaxed);
            if !out.status.success() {
                errors_bg
                    .lock()
                    .expect("lock errors")
                    .push(String::from_utf8_lossy(&out.stderr).into_owned());
                break;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let spend_line = stdout
                .lines()
                .find(|line| line.starts_with("spend\t$"))
                .unwrap_or_default();
            let raw_dollars = spend_line
                .strip_prefix("spend\t$")
                .and_then(|rest| rest.split(' ').next())
                .unwrap_or("0");
            let parsed: f64 = raw_dollars.parse().unwrap_or(-1.0);
            if parsed < max_seen - 1e-6 || parsed > 8.0 + 1e-6 {
                errors_bg.lock().expect("lock errors").push(format!(
                    "non-monotonic or double-counted spend ${parsed:.2} (max_seen=${max_seen:.2}):\n{stdout}"
                ));
                break;
            }
            max_seen = max_seen.max(parsed);
        }
    });

    wait_for("status poller running", || {
        poll_count.load(AtomicOrdering::Relaxed) >= 3
    });
    std::fs::write(swarm.package.join("trigger_leg1_reset"), "").expect("trigger leg 1 reset");
    wait_for("leg 2 started and ready after leg_budget reset", || {
        swarm.events_named("leg_reset").len() == 1
            && swarm.run.join("agents/1/home/l2_ready").exists()
    });

    let rep_out = swarm
        .command("replace")
        .arg("1")
        .output()
        .expect("live replace agent 1");
    assert!(
        rep_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_out.stderr)
    );
    wait_for("leg 3 started and ready after live replace", || {
        swarm.events_named("agent_replaced").len() == 1
            && swarm.run.join("agents/1/home/l3_ready").exists()
    });

    let polls_before_stop = poll_count.load(AtomicOrdering::Relaxed);
    wait_for("status poller ran after leg 3 ready", || {
        poll_count.load(AtomicOrdering::Relaxed) > polls_before_stop + 2
            || !poller_errors.lock().expect("lock errors").is_empty()
    });
    stop_poller.store(true, AtomicOrdering::Relaxed);
    poller.join().expect("join status poller");

    signal(&p2, "TERM");
    exited(&mut p2);
    wait_for("part 2 end event", || swarm.events_named("end").len() == 2);
    assert_eq!(swarm.last_end()["reason"], "interrupted");

    let recorded_errors = poller_errors.lock().expect("lock errors").clone();
    assert!(
        recorded_errors.is_empty(),
        "concurrent swarm status failed during reset/replace: {recorded_errors:?}"
    );

    assert!(swarm.work(1, "stale_from_leg3").exists());
    let journal_path = swarm.run.join("journal.jsonl");
    let full_journal = read(&journal_path);
    let mut lines: Vec<&str> = full_journal.lines().collect();
    let popped = lines.pop().expect("pop end line");
    assert!(popped.contains("\"event\":\"end\""), "{popped}");

    let crashed_leg_reset = json!({
        "event": "leg_reset",
        "at": 4102444800_u64,
        "agent": 1,
        "from_leg": 3,
        "leg": 4,
        "reason": "leg_budget",
        "model": "model-under-test",
        "prices": { "input": 2.0, "cached_input": 0.0, "output": 0.0 },
        "input_tokens": 1_000_000,
        "cached_input_tokens": 0,
        "output_tokens": 0,
        "dollars": 2.0,
        "new_epoch": {
            "agent": 1,
            "model": "model-under-test",
            "prices": { "input": 2.0, "cached_input": 0.0, "output": 0.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0
        },
        "trace_offset": 0
    })
    .to_string();
    lines.push(&crashed_leg_reset);
    std::fs::write(&journal_path, format!("{}\n", lines.join("\n")))
        .expect("write simulated mid-reset crashed journal");

    let leftover_quarantine = swarm.run.join("agents/cleanup-99999-0/locked_sub");
    std::fs::create_dir_all(&leftover_quarantine).expect("create leftover quarantine");
    std::fs::write(leftover_quarantine.join("item"), "trash").expect("write trash");
    std::fs::set_permissions(&leftover_quarantine, std::fs::Permissions::from_mode(0o000))
        .expect("lock quarantine subdir");

    let crashed_status = swarm.status();
    assert!(
        crashed_status.contains("run\tcrashed\n"),
        "{crashed_status}"
    );
    assert!(
        crashed_status.contains("\nspend\t$8.00 / $50.00\n"),
        "crashed mid-reset status must not double-count stale leg-3 journal: {crashed_status}"
    );
    assert!(
        crashed_status.contains("legs\tagent 1: leg 4 (2 resets)\n"),
        "{crashed_status}"
    );

    let drain_out = swarm.command("drain").output().expect("run swarm drain");
    assert!(
        drain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    assert!(
        swarm.work(1, "stale_from_leg3").exists(),
        "swarm drain must not mutate stale session directory"
    );
    assert_eq!(swarm.last_end()["spend_dollars"], 8.0);

    swarm.continued("agents_ended");
    assert!(!swarm.run.join("agents/1/home/leaked_leg3").exists());
    assert!(swarm.run.join("agents/1/home/l4_done").exists());
    assert!(!swarm.run.join("agents/cleanup-99999-0").exists());
    assert_eq!(swarm.last_end()["spend_dollars"], 9.0);
    let final_status = swarm.status();
    assert!(
        final_status.contains("\nspend\t$9.00 / $50.00\n"),
        "{final_status}"
    );
}

#[test]
fn relay_leg_cap_warning_delivers_between_tool_calls_for_budget_and_context_and_lets_inflight_submit_finish()
 {
    use std::sync::{Arc, Mutex};

    for invalid_pct in [100, 150] {
        let bad = Swarm::new(&["exit 1"]).with(
            "relay",
            json!({
                "leg_budget_dollars": 1.0,
                "leg_cap_warning_percent": invalid_pct,
            }),
        );
        let err = bad.refused();
        assert!(
            err.contains("relay.leg_cap_warning_percent"),
            "expected leg_cap_warning_percent rejection, got: {err}"
        );
        assert!(!bad.run.join("agents").exists());
    }

    let leg1_calls = Arc::new(Mutex::new(0_usize));
    let leg2_calls = Arc::new(Mutex::new(0_usize));
    let budget_warning_inputs = Arc::new(Mutex::new(Vec::<String>::new()));
    let context_warning_inputs = Arc::new(Mutex::new(Vec::<String>::new()));

    let l1_bg = Arc::clone(&leg1_calls);
    let l2_bg = Arc::clone(&leg2_calls);
    let bwarn_bg = Arc::clone(&budget_warning_inputs);
    let cwarn_bg = Arc::clone(&context_warning_inputs);

    let (port, _seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let input_str = body["input"].to_string();
        let is_leg2 = *l1_bg.lock().expect("l1") >= 5 && !input_str.contains("LEG1_STEP1_READY");

        if is_leg2 {
            let mut g = l2_bg.lock().expect("l2");
            *g += 1;
            let c = *g;
            drop(g);
            match c {
                1 => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l2_c1",
                        "until ls ../inbox/*-leg_cap_warning.md >/dev/null 2>&1; do sleep 0.02; done && printf '{\"valid\":true,\"dedup_key\":\"vault/context-cap\",\"tags\":{\"severity\":\"medium\"},\"notes\":\"saved on context warning\"}\\n' > poc2.txt && echo LEG2_STEP1_READY",
                        880_000,
                        0,
                        0,
                    ),
                ),
                2 => {
                    cwarn_bg.lock().expect("cwarn").push(input_str);
                    (
                        200,
                        "text/event-stream",
                        openai_sse_bash_with_usage(
                            "l2_c2",
                            "submit poc2.txt > ../home/l2_sub_num && until results | grep -q '^1\tvalid'; do sleep 0.02; done && ls -A ../inbox > ../home/l2_inbox_after && touch ../home/l2_done",
                            50_000,
                            0,
                            0,
                        ),
                    )
                }
                _ => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l2_hold",
                        "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                        10_000,
                        0,
                        0,
                    ),
                ),
            }
        } else {
            let mut g = l1_bg.lock().expect("l1");
            *g += 1;
            let c = *g;
            drop(g);
            match c {
                1 => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l1_c1",
                        "printf '{\"valid\":true,\"dedup_key\":\"vault/budget-cap\",\"tags\":{\"severity\":\"high\"},\"notes\":\"saved on exact 85% budget warning\"}\\n' > poc1.txt && echo LEG1_STEP1_READY",
                        450_000,
                        0,
                        0,
                    ),
                ),
                2 => {
                    assert!(
                        !input_str.contains("wiping your working directory"),
                        "no leg_cap_warning expected below 85% budget: {input_str}"
                    );
                    (
                        200,
                        "text/event-stream",
                        openai_sse_bash_with_usage(
                            "l1_c2",
                            "touch ../home/l1_one_below && until [ -e \"$PACKAGE/checked-one-below\" ]; do sleep 0.02; done && echo LEG1_STEP2_READY",
                            501_999,
                            0,
                            0,
                        ),
                    )
                }
                3 => {
                    assert!(
                        !input_str.contains("wiping your working directory"),
                        "no leg_cap_warning expected 1 token below 85% ($0.951999 / $1.12): {input_str}"
                    );
                    (
                        200,
                        "text/event-stream",
                        openai_sse_bash_with_usage(
                            "l1_c3",
                            "until ls ../inbox/*-leg_cap_warning.md >/dev/null 2>&1; do sleep 0.02; done && echo LEG1_STEP3_WARNED",
                            1,
                            0,
                            0,
                        ),
                    )
                }
                4 => {
                    bwarn_bg.lock().expect("bwarn").push(input_str);
                    (
                        200,
                        "text/event-stream",
                        openai_sse_bash_with_usage(
                            "l1_c4",
                            "submit poc1.txt > ../home/l1_sub_num && until results | grep -q '^1\tvalid'; do sleep 0.02; done && echo LEG1_SUBMITTED",
                            50_000,
                            0,
                            0,
                        ),
                    )
                }
                _ => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l1_c5",
                        "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                        200_000,
                        0,
                        0,
                    ),
                ),
            }
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!("bwrap"))
        .with("budget_dollars", json!(50.0))
        .with(
            "prices",
            json!({ "input": 1.0, "cached_input": 0.0, "output": 0.0 }),
        )
        .with("context_window_tokens", json!(1_000_000))
        .with("continue_minutes_min", json!(0.0))
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 1.12,
                "leg_cap_warning_percent": 85,
                "min_tool_calls": 50,
                "referee_interval_seconds": 3600,
            }),
        )
        .judge_json(json!({
            "command": "test -f poc1.txt && cat poc1.txt || cat poc2.txt",
            "objective": { "kind": "catalog" },
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        }));
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for(
        "leg 1 reached 1 token below 85% ($0.951999 / $1.12)",
        || swarm.run.join("agents/1/home/l1_one_below").exists(),
    );
    assert!(
        swarm.events_named("leg_cap_warning").is_empty(),
        "must not warn 1 token below 85%"
    );
    std::fs::write(swarm.package.join("checked-one-below"), "").expect("release l1_c2");

    wait_for(
        "leg 1 and leg 2 both received warnings and submitted findings",
        || {
            swarm.run.join("agents/1/home/l2_done").exists()
                && swarm.events_named("catalog").len() >= 2
        },
    );

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let snap1: Value =
        serde_json::from_str(&read(&swarm.run.join("parts/1/snapshot.json"))).expect("snap1");
    assert_eq!(snap1["relay"]["leg_cap_warning_percent"], 85);

    let bwarns = budget_warning_inputs.lock().expect("bwarn");
    assert_eq!(bwarns.len(), 1);
    assert!(
        bwarns[0].contains("85% of its budget") && bwarns[0].contains("`submit <file>...`"),
        "expected exact 85% ($0.952 / $1.12) budget leg_cap_warning in turn 4 transcript input, got: {}",
        bwarns[0]
    );
    assert!(
        !bwarns[0].contains("$0.95") && !bwarns[0].contains("$1.12") && !bwarns[0].contains("$1"),
        "leg_cap_warning must not leak USD amounts to agent transcript: {}",
        bwarns[0]
    );

    let cwarns = context_warning_inputs.lock().expect("cwarn");
    assert_eq!(cwarns.len(), 1);
    assert!(
        cwarns[0].contains("88% of its context window") && cwarns[0].contains("`submit <file>...`"),
        "expected context_window leg_cap_warning in leg 2 turn 2 transcript input, got: {}",
        cwarns[0]
    );

    let l2_inbox_after = read(&swarm.run.join("agents/1/home/l2_inbox_after"));
    assert!(
        !l2_inbox_after.contains("leg_cap_warning"),
        "leg_cap_warning must fire at most once per leg, got inbox: {l2_inbox_after}"
    );

    let warning_events = swarm.events_named("leg_cap_warning");
    assert_eq!(warning_events.len(), 2, "{warning_events:?}");
    assert_eq!(warning_events[0]["agent"], 1);
    assert_eq!(warning_events[0]["leg"], 1);
    assert_eq!(warning_events[0]["reason"], "leg_budget");
    assert_eq!(warning_events[0]["percent"], 85);
    assert_eq!(warning_events[1]["agent"], 1);
    assert_eq!(warning_events[1]["leg"], 2);
    assert_eq!(warning_events[1]["reason"], "context_window");
    assert_eq!(warning_events[1]["percent"], 88);

    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0]["from_leg"], 1);
    assert_eq!(resets[0]["leg"], 2);
    assert_eq!(resets[0]["reason"], "leg_budget");

    let catalog_json: Value =
        serde_json::from_str(&read(&swarm.run.join("catalog/catalog.json"))).expect("catalog.json");
    assert_eq!(
        catalog_json,
        json!([
            {
                "id": 1,
                "dedup_key": "vault/budget-cap",
                "tags": { "severity": "high" }
            },
            {
                "id": 2,
                "dedup_key": "vault/context-cap",
                "tags": { "severity": "medium" }
            }
        ])
    );
}

#[test]
fn relay_latches_context_cap_during_streaming_spool_staging_recovers_unseeded_and_spool_crashes_and_resets_exceeded_continue()
 {
    let worker = r#"
if [ -f "$session/home/my_leg" ]; then
    leg=$(cat "$session/home/my_leg")
else
    prev=0
    if [ -f "$PACKAGE/spawn_seq" ]; then
        prev=$(cat "$PACKAGE/spawn_seq")
    fi
    leg=$((prev + 1))
    echo "$leg" > "$PACKAGE/spawn_seq"
    echo "$leg" > "$session/home/my_leg"
fi

if [ "$leg" = "1" ]; then
    tmp_dir="$SMENOS_RUN/submit/1/1000-1.tmp"
    done_dir="$SMENOS_RUN/submit/1/1000-1"
    mkdir -p "$tmp_dir"
    echo 5 > "$tmp_dir/answer"
    printf '{"event":"model","at":%s,"input_tokens":10100,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    step=1
    while [ "$step" -le 25 ]; do
        sleep 0.004
        printf '%01024d\n' "$step" >> "$tmp_dir/pad"
        if [ "$step" = "10" ]; then
            printf '{"event":"model","at":%s,"input_tokens":0,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
        fi
        step=$((step + 1))
    done
    mv "$tmp_dir" "$done_dir"
    idle
elif [ "$leg" = "2" ]; then
    if [ -e "$PACKAGE/part3_exceeded_check" ]; then
        echo "UNEXPECTED_LEG2_EXECUTION_IN_PART3" > "$PACKAGE/leg2_ran_in_part3"
        exit 9
    elif [ -e "$PACKAGE/part2_continue" ]; then
        printf '{"event":"model","at":%s,"input_tokens":8600,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
        touch "$session/home/l2_p2_ready"
        idle
    else
        cp answer "$session/home/l2_seeded_answer"
        printf '{"event":"model","at":%s,"input_tokens":8500,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
        until ls "$session"/inbox/*-leg_cap_warning.md >/dev/null 2>&1; do sleep 0.02; done
        rm -f "$session"/inbox/*-leg_cap_warning.md
        printf '{"event":"model","at":%s,"input_tokens":1000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
        touch "$session/home/l2_p1_ready"
        idle
    fi
elif [ "$leg" = "3" ]; then
    cp answer "$session/home/l3_seeded_answer"
    touch "$session/home/l3_ready"
    idle
else
    if [ -e unseeded_trash ]; then
        echo "LEAKED_UNSEEDED_TRASH" > "$session/home/leaked_unseeded"
        exit 9
    fi
    cp answer "$session/home/l4_seeded_answer"
    touch "$session/home/l4_done"
    exit 1
fi
"#;

    let swarm = Swarm::new(&[worker])
        .starting_record("50\n")
        .with("minutes", json!(2.0))
        .with("budget_dollars", json!(50.0))
        .with("context_window_tokens", json!(10_000))
        .with(
            "prices",
            json!({ "input": 100.0, "cached_input": 0.0, "output": 0.0 }),
        )
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 5.0,
                "leg_cap_warning_percent": 80,
                "min_tool_calls": 50,
                "referee_interval_seconds": 3600,
            }),
        );

    let mut p1 = swarm.spawn();
    wait_for(
        "latched context_window reset after streaming spool copy and leg 2 warned once",
        || {
            swarm.run.join("agents/1/home/l2_p1_ready").exists()
                && swarm.events_named("record").len() >= 2
        },
    );
    signal(&p1, "TERM");
    exited(&mut p1);
    swarm.wait_end("interrupted");

    let resets_p1 = swarm.events_named("leg_reset");
    assert_eq!(resets_p1.len(), 1);
    assert_eq!(resets_p1[0]["from_leg"], 1);
    assert_eq!(resets_p1[0]["leg"], 2);
    assert_eq!(
        resets_p1[0]["reason"], "context_window",
        "latched context_window cap must fire even after last_context_tokens dropped to 0"
    );
    assert_eq!(
        swarm.events_named("leg_cap_warning").len(),
        1,
        "direct jump to 101% on leg 1 must not warn, and leg 2 at 85% warned once"
    );
    assert_eq!(swarm.events_named("leg_cap_warning")[0]["leg"], 2);
    assert_eq!(
        read(&swarm.run.join("agents/1/home/l2_seeded_answer")),
        "50\n"
    );
    assert_eq!(read(&swarm.run.join("record/answer")), "5\n");

    std::fs::write(swarm.package.join("part2_continue"), "").expect("mark part 2");
    let mut p2 = swarm.start("continue");
    wait_for(
        "leg 2 resumed in part 2 and rose back to 86% context",
        || swarm.run.join("agents/1/home/l2_p2_ready").exists(),
    );
    signal(&p2, "TERM");
    exited(&mut p2);
    wait_for("part 2 end", || swarm.events_named("end").len() == 2);
    assert_eq!(swarm.last_end()["reason"], "interrupted");

    let l2_warnings: Vec<Value> = swarm
        .events_named("leg_cap_warning")
        .into_iter()
        .filter(|ev| ev["leg"] == 2)
        .collect();
    assert_eq!(
        l2_warnings.len(),
        1,
        "leg_cap_warning must fire at most once per leg across continue parts: {l2_warnings:?}"
    );

    std::fs::write(swarm.package.join("part3_exceeded_check"), "").expect("mark part 3");
    let swarm = swarm.with(
        "relay",
        json!({
            "leg_budget_dollars": 1.5,
            "leg_cap_warning_percent": 80,
            "min_tool_calls": 50,
            "referee_interval_seconds": 3600,
        }),
    );
    let mut p3 = swarm.start("continue");
    wait_for("part 3 immediately reset exceeded leg 2 into leg 3", || {
        swarm.run.join("agents/1/home/l3_ready").exists()
    });
    signal(&p3, "TERM");
    exited(&mut p3);
    wait_for("part 3 end", || swarm.events_named("end").len() == 3);
    assert_eq!(swarm.last_end()["reason"], "interrupted");

    assert!(
        !swarm.package.join("leg2_ran_in_part3").exists(),
        "already-exceeded leg 2 must reset before starting an agent turn on continue"
    );
    let resets_p3 = swarm.events_named("leg_reset");
    assert_eq!(resets_p3.len(), 2);
    assert_eq!(resets_p3[1]["from_leg"], 2);
    assert_eq!(resets_p3[1]["leg"], 3);
    assert_eq!(resets_p3[1]["reason"], "leg_budget");
    assert_eq!(
        read(&swarm.run.join("agents/1/home/l3_seeded_answer")),
        "5\n"
    );

    let quarantine_before_replace = swarm.run.join("agents/cleanup-77777-0");
    std::fs::create_dir_all(&quarantine_before_replace).expect("create quarantine");
    std::fs::write(quarantine_before_replace.join("trash"), "x").expect("write quarantine file");

    swarm.replace(1);
    assert!(
        !quarantine_before_replace.exists(),
        "offline replace must sweep leftover quarantine directories"
    );
    assert!(!swarm.run.join("agents/1").exists());
    assert_eq!(
        read(&swarm.run.join("agents/.leg-1")),
        "0\n",
        "offline replace must leave explicit unseeded sentinel 0 rather than missing marker"
    );

    let quarantine_retry = swarm.run.join("agents/cleanup-88888-0");
    std::fs::create_dir_all(&quarantine_retry).expect("create retry quarantine");
    let retry_err = swarm.refuses("replace", &["1"]);
    assert!(retry_err.contains("has no session"), "{retry_err}");
    assert!(
        !quarantine_retry.exists(),
        "offline replace must sweep quarantines even when target session is already absent"
    );

    let stale_spooled = swarm.run.join("submit/1/9999-1");
    std::fs::create_dir_all(&stale_spooled).expect("create stale spooled submission");
    std::fs::write(stale_spooled.join("answer"), "1\n").expect("write stale answer 1");

    let unseeded_work = swarm.run.join("agents/1/work");
    std::fs::create_dir_all(&unseeded_work).expect("create unseeded agents/1/work");
    std::fs::write(unseeded_work.join("unseeded_trash"), "stale").expect("write unseeded_trash");

    swarm.continued("agents_ended");
    assert!(!swarm.run.join("agents/1/home/leaked_unseeded").exists());
    assert!(swarm.run.join("agents/1/home/l4_done").exists());
    assert_eq!(
        read(&swarm.run.join("agents/1/home/l4_seeded_answer")),
        "5\n",
        "unseeded .leg-1 == 0 directory must be swept and freshly seeded with winning record 5"
    );
    assert_eq!(read(&swarm.run.join("agents/.leg-1")), "4\n");
    assert_eq!(
        read(&swarm.run.join("record/answer")),
        "5\n",
        "old spooled submission from interrupted offline replace must not be accepted onto leg 4"
    );
    assert!(!swarm.run.join("results/1/2.json").exists());
}

#[test]
fn relay_peak_context_cap_per_dir_staging_idempotent_warning_and_spool_quarantine_recovery() {
    let worker = r#"
if [ -f "$session/home/r2_leg" ]; then
    leg=$(cat "$session/home/r2_leg")
else
    prev=0
    if [ -f "$PACKAGE/r2_seq" ]; then
        prev=$(cat "$PACKAGE/r2_seq")
    fi
    leg=$((prev + 1))
    echo "$leg" > "$PACKAGE/r2_seq"
    echo "$leg" > "$session/home/r2_leg"
fi

if [ "$leg" = "1" ]; then
    now=$(date +%s)
    printf '{"event":"model","at":%s,"input_tokens":10100,"cached_input_tokens":0,"output_tokens":0}\n{"event":"model","at":%s,"input_tokens":5000,"cached_input_tokens":0,"output_tokens":0}\n' "$now" "$now" >> "$session/journal.jsonl"
    idle
elif [ "$leg" = "2" ]; then
    if [ -e "$PACKAGE/part2_after_latched_interrupt" ]; then
        echo "ESCAPED_LATCHED_LEG2" > "$PACKAGE/leg2_escaped"
        exit 9
    fi
    tmp2="$SMENOS_RUN/submit/1/2000-1.tmp"
    mkdir -p "$tmp2"
    echo 45 > "$tmp2/answer"
    printf '{"event":"model","at":%s,"input_tokens":10100,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    step=1
    while :; do
        sleep 0.004
        printf '%01024d\n' "$step" >> "$tmp2/pad"
        if [ "$step" = "15" ]; then
            printf '{"event":"model","at":%s,"input_tokens":0,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
        fi
        if [ "$step" = "25" ]; then
            touch "$session/home/leg2_latched_dropped"
        fi
        step=$((step + 1))
    done
elif [ "$leg" = "3" ]; then
    big_tmp="$SMENOS_RUN/submit/1/3001-1.tmp"
    big_done="$SMENOS_RUN/submit/1/3001-1"
    small_tmp="$SMENOS_RUN/submit/1/3002-1.tmp"
    small_done="$SMENOS_RUN/submit/1/3002-1"
    late_tmp="$SMENOS_RUN/submit/1/3003-1.tmp"
    late_done="$SMENOS_RUN/submit/1/3003-1"
    mkdir -p "$big_tmp" "$small_tmp"
    dd if=/dev/zero bs=4096 count=8 of="$big_tmp/pad" 2>/dev/null
    echo 40 > "$big_tmp/answer"
    echo 30 > "$small_tmp/answer"
    printf '{"event":"model","at":%s,"input_tokens":10100,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    step=1
    while [ "$step" -le 30 ]; do
        sleep 0.004
        if [ "$step" -lt 8 ]; then
            printf '%0512d\n' "$step" >> "$big_tmp/pad"
        elif [ "$step" = "8" ]; then
            mv "$big_tmp" "$big_done"
            mkdir -p "$late_tmp"
            echo 10 > "$late_tmp/answer"
        fi
        if [ "$step" -le 20 ]; then
            printf '%0512d\n' "$step" >> "$small_tmp/pad"
        fi
        if [ "$step" -ge 8 ]; then
            printf '%02048d\n' "$step" >> "$late_tmp/pad"
        fi
        if [ "$step" = "20" ]; then
            mv "$small_tmp" "$small_done"
        fi
        step=$((step + 1))
    done
    mv "$late_tmp" "$late_done" 2>/dev/null || true
    idle
elif [ "$leg" = "4" ]; then
    if [ -e "$PACKAGE/part3_warning_crash_A" ]; then
        ls "$session"/inbox/*-leg_cap_warning.md | wc -l | tr -d ' ' > "$session/home/warn_count_A"
        touch "$session/home/leg4_checked_A"
        idle
    elif [ -e "$PACKAGE/part4_warning_crash_B" ]; then
        ls "$session"/inbox/*-leg_cap_warning.md | wc -l | tr -d ' ' > "$session/home/warn_count_B"
        touch "$session/home/leg4_checked_B"
        exit 1
    else
        touch "$session/home/leg4_started"
        idle
    fi
else
    exit 1
fi
"#;

    let swarm = Swarm::new(&[worker])
        .starting_record("50\n")
        .with("minutes", json!(2.0))
        .with("budget_dollars", json!(50.0))
        .with("max_pending_per_agent", json!(4))
        .with("context_window_tokens", json!(10_000))
        .with(
            "prices",
            json!({ "input": 0.0, "cached_input": 0.0, "output": 0.0 }),
        )
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 5.0,
                "leg_cap_warning_percent": 85,
                "min_tool_calls": 50,
                "referee_interval_seconds": 3600,
            }),
        );

    let mut p1 = swarm.spawn();
    wait_for(
        "batched 10100+5000 read reset leg 1 and leg 2 latched then dropped context to 0",
        || {
            swarm
                .run
                .join("agents/1/home/leg2_latched_dropped")
                .exists()
        },
    );
    assert_eq!(swarm.events_named("leg_reset").len(), 1);
    assert_eq!(swarm.events_named("leg_reset")[0]["from_leg"], 1);
    assert_eq!(
        swarm.events_named("leg_reset")[0]["reason"],
        "context_window"
    );

    signal(&p1, "TERM");
    exited(&mut p1);
    swarm.wait_end("interrupted");
    assert_eq!(
        swarm.events_named("leg_reset").len(),
        1,
        "leg 2 must still be unreset when interrupted during active staging grace"
    );

    std::fs::write(swarm.package.join("part2_after_latched_interrupt"), "").expect("mark part 2");
    let mut p2 = swarm.start("continue");
    wait_for(
        "continue reset leg 2 via peak_context_tokens and leg 3 ran per-dir staging into leg 4",
        || {
            swarm.run.join("agents/1/home/leg4_started").exists()
                && swarm.run.join("results/1/2.json").exists()
        },
    );
    signal(&p2, "TERM");
    exited(&mut p2);
    wait_for("part 2 end", || swarm.events_named("end").len() == 2);
    assert_eq!(swarm.last_end()["reason"], "interrupted");

    assert!(
        !swarm.package.join("leg2_escaped").exists(),
        "interrupted latched context_window leg 2 must reset on continue before running"
    );
    assert!(!swarm.run.join("submit/1/2000-1.tmp").exists());
    let resets_after_p2 = swarm.events_named("leg_reset");
    assert_eq!(resets_after_p2.len(), 3, "{resets_after_p2:?}");
    assert_eq!(resets_after_p2[1]["from_leg"], 2);
    assert_eq!(resets_after_p2[1]["leg"], 3);
    assert_eq!(resets_after_p2[1]["reason"], "context_window");
    assert_eq!(resets_after_p2[2]["from_leg"], 3);
    assert_eq!(resets_after_p2[2]["leg"], 4);
    assert_eq!(resets_after_p2[2]["reason"], "context_window");

    assert_eq!(read(&swarm.run.join("record/answer")), "30\n");
    assert!(
        !swarm.run.join("results/1/3.json").exists(),
        "late.tmp created after cap detection must not receive staging grace"
    );

    let journal_path = swarm.run.join("journal.jsonl");
    let prev_journal = read(&journal_path);
    let injected_warn_ev = json!({
        "event": "leg_cap_warning",
        "at": 4102444800_u64,
        "agent": 1,
        "leg": 4,
        "reason": "context_window",
        "percent": 85
    })
    .to_string();
    let mut jlines: Vec<&str> = prev_journal.lines().collect();
    let end2 = jlines.pop().expect("pop part 2 end");
    jlines.push(&injected_warn_ev);
    jlines.push(end2);
    std::fs::write(&journal_path, format!("{}\n", jlines.join("\n")))
        .expect("inject leg_cap_warning before inbox publication");
    std::fs::write(swarm.run.join("agents/.warned-1"), "0\n").expect("reset .warned-1");

    let orphan_spool_q1 = swarm.run.join("submit/cleanup-55555-0");
    std::fs::create_dir_all(&orphan_spool_q1).expect("create submit quarantine 1");
    std::fs::write(orphan_spool_q1.join("answer"), "1\n").expect("write orphan answer");

    std::fs::write(swarm.package.join("part3_warning_crash_A"), "").expect("mark part 3");
    let mut p3 = swarm.start("continue");
    wait_for("part 3 reconciled missing inbox warning file", || {
        swarm.run.join("agents/1/home/leg4_checked_A").exists()
    });
    signal(&p3, "TERM");
    exited(&mut p3);
    wait_for("part 3 end", || swarm.events_named("end").len() == 3);

    assert!(
        !orphan_spool_q1.exists(),
        "swarm continue must sweep submit/cleanup-* quarantine directories"
    );
    assert_eq!(read(&swarm.run.join("agents/1/home/warn_count_A")), "1\n");
    assert_eq!(read(&swarm.run.join("agents/.warned-1")), "4\n");
    let leg4_warns_after_p3: Vec<Value> = swarm
        .events_named("leg_cap_warning")
        .into_iter()
        .filter(|e| e["leg"] == 4)
        .collect();
    assert_eq!(leg4_warns_after_p3.len(), 1);

    let without_warn_journal: String = read(&journal_path)
        .lines()
        .filter(|line| {
            !line.contains("\"event\":\"leg_cap_warning\"") || !line.contains("\"leg\":4")
        })
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&journal_path, without_warn_journal)
        .expect("remove leg 4 warning from journal to simulate crash after inbox write");
    std::fs::write(swarm.run.join("agents/.warned-1"), "0\n").expect("clear .warned-1");
    std::fs::write(
        swarm.run.join("agents/1/inbox/99999999-leg_cap_warning.md"),
        "This leg has used 85% of its context window and resets at 100%, wiping your working directory; submit any verified work now with `submit <file>...`.\n",
    )
    .expect("inject pre-crash timestamped inbox warning");
    std::fs::write(
        swarm.run.join("agents/1/journal.jsonl"),
        "{\"event\":\"model\",\"at\":100,\"input_tokens\":8600,\"cached_input_tokens\":0,\"output_tokens\":0}\n",
    )
    .expect("set leg 4 context to 86%");

    let _ = std::fs::remove_file(swarm.package.join("part3_warning_crash_A"));
    std::fs::write(swarm.package.join("part4_warning_crash_B"), "").expect("mark part 4");
    swarm.continued("agents_ended");
    assert_eq!(
        read(&swarm.run.join("agents/1/home/warn_count_B")),
        "1\n",
        "crash between inbox write and journal append must not leave duplicate inbox warning files"
    );
    let leg4_warns_after_p4: Vec<Value> = swarm
        .events_named("leg_cap_warning")
        .into_iter()
        .filter(|e| e["leg"] == 4)
        .collect();
    assert_eq!(leg4_warns_after_p4.len(), 1);

    let orphan_spool_q2 = swarm.run.join("submit/cleanup-66666-0");
    std::fs::create_dir_all(&orphan_spool_q2).expect("create submit quarantine 2");
    std::fs::write(orphan_spool_q2.join("answer"), "2\n").expect("write orphan answer 2");
    swarm.replace(1);
    assert!(
        !orphan_spool_q2.exists(),
        "offline swarm replace must sweep submit/cleanup-* quarantine directories"
    );
}

#[test]
fn relay_blocks_same_leg_restarts_after_hard_cap_verifies_staging_inode_and_sweeps_inbox_temps() {
    let worker = r#"
if [ -f "$session/home/r3_leg" ]; then
    leg=$(cat "$session/home/r3_leg")
else
    prev=0
    if [ -f "$PACKAGE/r3_seq" ]; then
        prev=$(cat "$PACKAGE/r3_seq")
    fi
    leg=$((prev + 1))
    echo "$leg" > "$PACKAGE/r3_seq"
    echo "$leg" > "$session/home/r3_leg"
fi
echo "$leg" >> "$PACKAGE/r3_starts"

if [ "$leg" = "1" ]; then
    tmp1="$SMENOS_RUN/submit/1/1001-1.tmp"
    mkdir -p "$tmp1"
    echo 45 > "$tmp1/answer"
    printf '{"event":"model","at":%s,"input_tokens":10100,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    step=1
    while [ "$step" -le 12 ]; do
        sleep 0.004
        printf '%0512d\n' "$step" >> "$tmp1/pad"
        step=$((step + 1))
    done
    exit 1
elif [ "$leg" = "2" ]; then
    tmp2="$SMENOS_RUN/submit/1/2001-1.tmp"
    mkdir -p "$tmp2"
    echo 42 > "$tmp2/answer"
    printf '{"event":"model","at":%s,"input_tokens":10100,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    step=1
    while :; do
        sleep 0.004
        printf '%0512d\n' "$step" >> "$tmp2/pad"
        if [ "$step" = "10" ]; then
            touch "$session/home/leg2_latched"
        fi
        step=$((step + 1))
    done
elif [ "$leg" = "3" ]; then
    cat "$session"/inbox/*-modified.md > "$PACKAGE/observed_leg3_note" 2>/dev/null || true
    same_tmp="$SMENOS_RUN/submit/1/3001-1.tmp"
    same_done="$SMENOS_RUN/submit/1/3001-1"
    other_tmp="$SMENOS_RUN/submit/1/3002-1.tmp"
    other_done="$SMENOS_RUN/submit/1/3002-1"
    mkdir -p "$same_tmp" "$other_tmp"
    dd if=/dev/zero bs=1024 count=4 of="$same_tmp/pad" 2>/dev/null
    dd if=/dev/zero bs=1024 count=1 of="$other_tmp/pad" 2>/dev/null
    echo 40 > "$same_tmp/answer"
    echo 30 > "$other_tmp/answer"
    printf '{"event":"model","at":%s,"input_tokens":10100,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    step=1
    while [ "$step" -le 10 ]; do
        sleep 0.004
        printf '%0256d\n' "$step" >> "$same_tmp/pad"
        printf '%0256d\n' "$step" >> "$other_tmp/pad"
        step=$((step + 1))
    done
    mv "$same_tmp" "$same_done"
    mv "$other_tmp" "$other_done"
    mkdir -p "$same_tmp"
    dd if=/dev/zero bs=1024 count=32 of="$same_tmp/pad" 2>/dev/null
    echo 10 > "$same_tmp/answer"
    step=1
    while [ "$step" -le 25 ]; do
        sleep 0.004
        printf '%01024d\n' "$step" >> "$same_tmp/pad"
        step=$((step + 1))
    done
    mv "$same_tmp" "$SMENOS_RUN/submit/1/3003-1" 2>/dev/null || true
    idle
elif [ "$leg" = "4" ]; then
    if [ -e "$PACKAGE/part2_check_inbox_sweep" ]; then
        ls -a "$session/inbox" > "$session/home/leg4_inbox_list_p2"
        touch "$session/home/leg4_checked_p2"
        idle
    fi
    printf 'abandoned' > "$session/inbox/.smenos-tmp-99999-0"
    printf '{"event":"model","at":%s,"input_tokens":8600,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    until [ -f "$session/inbox/4-leg_cap_warning.md" ]; do
        sleep 0.005
    done
    ls -a "$session/inbox" > "$session/home/leg4_inbox_list_p1"
    touch "$session/home/leg4_warned_p1"
    idle
else
    exit 0
fi
"#;

    let swarm = Swarm::new(&[worker])
        .starting_record("50\n")
        .with("minutes", json!(2.0))
        .with("budget_dollars", json!(50.0))
        .with("restarts_max", json!(2))
        .with("continue_wait_seconds", json!(0))
        .with("max_pending_per_agent", json!(4))
        .with("context_window_tokens", json!(10_000))
        .with(
            "prices",
            json!({ "input": 0.0, "cached_input": 0.0, "output": 0.0 }),
        )
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 5.0,
                "leg_cap_warning_percent": 85,
                "min_tool_calls": 50,
                "referee_interval_seconds": 3600,
            }),
        );

    let mut p1 = swarm.spawn();
    wait_for(
        "leg 1 EXIT_RESTART reset immediately to leg 2 without same-leg restart",
        || swarm.run.join("agents/1/home/leg2_latched").exists(),
    );
    assert_eq!(
        read(&swarm.package.join("r3_starts")),
        "1\n2\n",
        "EXIT_RESTART on capped leg 1 must reset to leg 2 instead of launching another turn on leg 1"
    );
    assert_eq!(swarm.events_named("leg_reset").len(), 1);
    assert_eq!(swarm.events_named("leg_reset")[0]["from_leg"], 1);
    assert_eq!(swarm.events_named("leg_reset")[0]["leg"], 2);
    assert_eq!(
        swarm.events_named("leg_reset")[0]["reason"],
        "context_window"
    );

    let mod_out = swarm
        .command("modify")
        .args(["1", "--restart", "--message", "operator note"])
        .output()
        .expect("run live swarm modify --restart");
    assert!(
        mod_out.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_out.stderr)
    );

    wait_for(
        "modify --restart reset capped leg 2 -> leg 3, and leg 3 reset on same-name inode swap -> leg 4",
        || {
            swarm.run.join("agents/1/home/leg4_warned_p1").exists()
                && swarm.run.join("results/1/2.json").exists()
        },
    );

    signal(&p1, "TERM");
    exited(&mut p1);
    swarm.wait_end("interrupted");

    assert_eq!(
        read(&swarm.package.join("r3_starts")),
        "1\n2\n3\n4\n",
        "neither EXIT_RESTART nor live modify --restart may launch a second process on a capped leg"
    );
    assert_eq!(
        read(&swarm.package.join("observed_leg3_note")),
        "operator note\n"
    );
    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 3, "{resets:?}");
    assert_eq!(resets[1]["from_leg"], 2);
    assert_eq!(resets[1]["leg"], 3);
    assert_eq!(resets[1]["reason"], "context_window");
    assert_eq!(resets[2]["from_leg"], 3);
    assert_eq!(resets[2]["leg"], 4);
    assert_eq!(resets[2]["reason"], "context_window");

    assert_eq!(read(&swarm.run.join("record/answer")), "30\n");
    assert!(
        !swarm.run.join("results/1/3.json").exists(),
        "replacement directory reusing 3001-1.tmp name with new inode must not inherit staging grace"
    );

    let p1_inbox_list = read(&swarm.run.join("agents/1/home/leg4_inbox_list_p1"));
    assert!(
        p1_inbox_list.contains("4-leg_cap_warning.md") && !p1_inbox_list.contains(".smenos-tmp-"),
        "warning publication must sweep abandoned .smenos-tmp-* files from inbox: {p1_inbox_list:?}"
    );

    std::fs::write(
        swarm.run.join("agents/1/inbox/.smenos-tmp-88888-0"),
        "abandoned on crash",
    )
    .expect("plant abandoned temp before continue");
    std::fs::write(swarm.package.join("part2_check_inbox_sweep"), "").expect("mark part 2");
    let mut p2 = swarm.start("continue");
    wait_for("part 2 checked inbox after continue sweep", || {
        swarm.run.join("agents/1/home/leg4_checked_p2").exists()
    });
    signal(&p2, "TERM");
    exited(&mut p2);
    wait_for("part 2 end", || swarm.events_named("end").len() == 2);

    let p2_inbox_list = read(&swarm.run.join("agents/1/home/leg4_inbox_list_p2"));
    assert!(
        !p2_inbox_list.contains(".smenos-tmp-"),
        "swarm continue must sweep abandoned .smenos-tmp-* files from inbox: {p2_inbox_list:?}"
    );
}

#[test]
fn relay_ieee754_exact_budget_exhaustion_persisted_latch_across_raised_limits_and_warning_delivery_reconciliation()
 {
    let worker = r#"
if [ -f "$session/home/r4_leg" ]; then
    leg=$(cat "$session/home/r4_leg")
else
    prev=0
    if [ -f "$PACKAGE/r4_seq" ]; then
        prev=$(cat "$PACKAGE/r4_seq")
    fi
    leg=$((prev + 1))
    echo "$leg" > "$PACKAGE/r4_seq"
    echo "$leg" > "$session/home/r4_leg"
fi
echo "$leg" >> "$PACKAGE/r4_starts"

if [ "$leg" = "1" ]; then
    if [ ! -f "$session/home/leg1_turn1_done" ]; then
        touch "$session/home/leg1_turn1_done"
        printf '{"event":"model","at":%s,"input_tokens":49999,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
        exit 0
    fi
    printf '{"event":"model","at":%s,"input_tokens":1,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    exit 1
elif [ "$leg" = "2" ]; then
    printf '{"event":"model","at":%s,"input_tokens":50000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    exit 1
elif [ "$leg" = "3" ]; then
    if [ ! -e "$PACKAGE/part2a_epoch1" ]; then
        touch "$session/home/leg3_waiting_p1"
        idle
    fi
    if [ ! -e "$PACKAGE/part2_two_epoch" ]; then
        printf '{"event":"model","at":%s,"input_tokens":0,"cached_input_tokens":0,"output_tokens":7000}\n' "$(date +%s)" >> "$session/journal.jsonl"
        touch "$session/home/leg3_part1_ready"
        idle
    fi
    printf '{"event":"model","at":%s,"input_tokens":0,"cached_input_tokens":0,"output_tokens":1000}\n' "$(date +%s)" >> "$session/journal.jsonl"
    exit 1
elif [ "$leg" = "4" ]; then
    if [ -e "$PACKAGE/part3_raised_limits" ]; then
        echo "ESCAPED_LEG4" > "$PACKAGE/leg4_escaped"
        exit 9
    fi
    tmp4="$SMENOS_RUN/submit/1/4001-1.tmp"
    mkdir -p "$tmp4"
    echo 25 > "$tmp4/answer"
    printf '{"event":"model","at":%s,"input_tokens":10100,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    step=1
    while :; do
        sleep 0.004
        printf '%0512d\n' "$step" >> "$tmp4/pad"
        if [ "$step" = "15" ]; then
            printf '{"event":"model","at":%s,"input_tokens":0,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
        fi
        if [ "$step" = "25" ]; then
            touch "$session/home/leg4_latched_ready"
        fi
        step=$((step + 1))
    done
elif [ "$leg" = "5" ]; then
    if [ ! -f "$session/home/leg5_simulated_crash" ]; then
        touch "$session/home/leg5_simulated_crash"
        printf '{"items":[{"type":"message","role":"user","content":[{"type":"input_text","text":"This leg has used 86%% of its context window and resets at 100%%, wiping your working directory; submit any verified work now with `submit <file>...`."}]}]}\n' > "$session/transcript.json"
        printf 'This leg has used 86%% of its context window and resets at 100%%, wiping your working directory; submit any verified work now with `submit <file>...`.\n' > "$session/inbox/5-leg_cap_warning.md"
        exit 1
    fi
    if [ -e "$PACKAGE/part4_continue_reconcile" ]; then
        ls "$session/inbox" > "$session/home/leg5_inbox_after_continue"
        touch "$session/home/leg5_continue_checked"
        idle
    fi
    ls "$session/inbox" > "$session/home/leg5_inbox_after_restart"
    touch "$session/home/leg5_restart_checked"
    idle
else
    idle
fi
"#;

    let swarm = Swarm::new(&[worker])
        .starting_record("50\n")
        .with("minutes", json!(2.0))
        .with("budget_dollars", json!(50.0))
        .with("restarts_max", json!(2))
        .with("continue_wait_seconds", json!(0))
        .with("context_window_tokens", json!(100_000))
        .with(
            "prices",
            json!({ "input": 9.2, "cached_input": 0.5, "output": 2.0 }),
        )
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 0.46,
                "leg_cap_warning_percent": 85,
                "min_tool_calls": 50,
                "referee_interval_seconds": 3600,
            }),
        );

    let mut p1 = swarm.spawn();
    wait_for(
        "leg 1 (49999 -> continue -> +1 = 50000 reset) and leg 2 (50000 exact reset) reached leg 3",
        || swarm.run.join("agents/1/home/leg3_waiting_p1").exists(),
    );
    signal(&p1, "TERM");
    exited(&mut p1);
    swarm.wait_end("interrupted");

    assert_eq!(
        read(&swarm.package.join("r4_starts")),
        "1\n1\n2\n3\n",
        "49,999 tokens must allow one continuation on leg 1, while exact 50,000 tokens ($0.46) must reset immediately on both leg 1 and leg 2"
    );
    let p1_resets = swarm.events_named("leg_reset");
    assert_eq!(p1_resets.len(), 2);
    assert_eq!(p1_resets[0]["from_leg"], 1);
    assert_eq!(p1_resets[0]["reason"], "leg_budget");
    assert_eq!(p1_resets[0]["input_tokens"], 50_000);
    assert_eq!(p1_resets[1]["from_leg"], 2);
    assert_eq!(p1_resets[1]["reason"], "leg_budget");
    assert_eq!(p1_resets[1]["input_tokens"], 50_000);

    let p1_warnings = swarm.events_named("leg_cap_warning");
    assert_eq!(
        p1_warnings.len(),
        1,
        "leg 1 at 49,999 tokens emits 99% warning, whereas leg 2 jumping straight to 50,000 tokens (100% exhaustion) must emit zero warning: {p1_warnings:?}"
    );
    assert_eq!(p1_warnings[0]["leg"], 1);
    assert_eq!(p1_warnings[0]["percent"], 99);

    std::fs::write(swarm.package.join("part2a_epoch1"), "").expect("mark part 2a");
    let swarm = swarm
        .with(
            "prices",
            json!({ "input": 0.0, "cached_input": 0.0, "output": 100.0 }),
        )
        .with("context_window_tokens", json!(10_000))
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 0.80,
                "leg_cap_warning_percent": 85,
                "min_tool_calls": 50,
                "referee_interval_seconds": 3600,
            }),
        );
    let mut p2a = swarm.start("continue");
    wait_for("leg 3 part 1 recorded $0.70 epoch", || {
        swarm.run.join("agents/1/home/leg3_part1_ready").exists()
    });
    signal(&p2a, "TERM");
    exited(&mut p2a);
    wait_for("part 2a end", || swarm.events_named("end").len() == 2);

    std::fs::write(swarm.package.join("part2_two_epoch"), "").expect("mark part 2b");
    let swarm = swarm.with(
        "prices",
        json!({ "input": 0.1, "cached_input": 0.0, "output": 100.0 }),
    );
    let mut p2b = swarm.start("continue");
    wait_for(
        "two-epoch $0.70 + $0.10 = $0.80 reset leg 3 -> leg 4 and leg 4 armed persisted latch",
        || {
            swarm.run.join("agents/1/home/leg4_latched_ready").exists()
                && swarm.run.join("agents/.latched-1").exists()
        },
    );
    assert_eq!(
        read(&swarm.run.join("agents/.latched-1")),
        "4 context_window\n"
    );
    signal(&p2b, "TERM");
    exited(&mut p2b);
    wait_for("part 2b end", || swarm.events_named("end").len() == 3);

    let p2b_resets = swarm.events_named("leg_reset");
    assert_eq!(
        p2b_resets.len(),
        3,
        "leg 3 must have reset on $0.70 + $0.10 == $0.80, while leg 4 was interrupted during active staging grace"
    );
    assert_eq!(p2b_resets[2]["from_leg"], 3);
    assert_eq!(p2b_resets[2]["leg"], 4);
    assert_eq!(p2b_resets[2]["reason"], "leg_budget");

    std::fs::write(swarm.package.join("part3_raised_limits"), "").expect("mark part 3");
    let swarm = swarm.with("context_window_tokens", json!(50_000)).with(
        "relay",
        json!({
            "leg_budget_dollars": 10.0,
            "leg_cap_warning_percent": 85,
            "min_tool_calls": 50,
            "referee_interval_seconds": 3600,
        }),
    );
    let mut p3 = swarm.start("continue");
    wait_for(
        "persisted .latched-1 reset leg 4 -> leg 5 despite raised limits and EXIT_RESTART reconciled warning inbox",
        || {
            swarm
                .run
                .join("agents/1/home/leg5_restart_checked")
                .exists()
        },
    );
    signal(&p3, "TERM");
    exited(&mut p3);
    wait_for("part 3 end", || swarm.events_named("end").len() == 4);

    assert!(
        !swarm.package.join("leg4_escaped").exists(),
        "already-latched leg 4 reset must survive raised limits across swarm continue"
    );
    assert_eq!(read(&swarm.run.join("agents/.latched-1")), "0\n");
    let p3_resets = swarm.events_named("leg_reset");
    assert_eq!(p3_resets.len(), 4);
    assert_eq!(p3_resets[3]["from_leg"], 4);
    assert_eq!(p3_resets[3]["leg"], 5);
    assert_eq!(p3_resets[3]["reason"], "context_window");
    assert!(
        !read(&swarm.run.join("agents/1/home/leg5_inbox_after_restart"))
            .contains("leg_cap_warning"),
        "EXIT_RESTART must remove un-unlinked leg_cap_warning from inbox when transcript.json already contains it"
    );

    std::fs::write(
        swarm.run.join("agents/1/inbox/5-leg_cap_warning.md"),
        "This leg has used 86% of its context window and resets at 100%, wiping your working directory; submit any verified work now with `submit <file>...`.\n",
    )
    .expect("re-plant un-unlinked warning before continue");
    std::fs::write(swarm.package.join("part4_continue_reconcile"), "").expect("mark part 4");
    let mut p4 = swarm.start("continue");
    wait_for("part 4 reconciled warning inbox on continue", || {
        swarm
            .run
            .join("agents/1/home/leg5_continue_checked")
            .exists()
    });
    signal(&p4, "TERM");
    exited(&mut p4);
    wait_for("part 4 end", || swarm.events_named("end").len() == 5);
    assert!(
        !read(&swarm.run.join("agents/1/home/leg5_inbox_after_continue"))
            .contains("leg_cap_warning"),
        "swarm continue must remove un-unlinked leg_cap_warning from inbox when transcript.json already contains it, even when .warned-1 is already set"
    );
}

fn test_url_decode(raw: &str) -> String {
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

fn test_base64url_nopad(bytes: &[u8]) -> String {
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

#[test]
fn smenos_auth_login_list_and_remove_cover_api_key_chatgpt_oauth_and_legacy_accounts() {
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};

    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("the tests' directory")
        .join(format!(
            "auth-cli-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
    let config_dir = root.join("smenos-cfg");

    let run_auth = |args: &[&str], stdin_data: Option<&str>| -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &config_dir)
            .args(args)
            .stdin(if stdin_data.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn smenos auth");
        if let Some(input) = stdin_data {
            let mut pipe = child.stdin.take().expect("stdin pipe");
            let _ = pipe.write_all(input.as_bytes());
        }
        child.wait_with_output().expect("wait smenos auth")
    };

    let empty_list = run_auth(&["auth", "list"], None);
    assert!(empty_list.status.success());
    assert_eq!(String::from_utf8_lossy(&empty_list.stdout), "");

    let login_openai = run_auth(
        &["auth", "login", "openai"],
        Some("  sk-openai-sec-111  \r\n"),
    );
    assert!(
        login_openai.status.success(),
        "{}",
        String::from_utf8_lossy(&login_openai.stderr)
    );
    let openai_auth_path = config_dir.join("accounts/openai/auth.json");
    assert_eq!(
        std::fs::metadata(&config_dir)
            .expect("config dir meta")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(config_dir.join("accounts"))
            .expect("accounts dir meta")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(config_dir.join("accounts/openai"))
            .expect("account dir meta")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&openai_auth_path)
            .expect("auth.json meta")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let openai_json: Value = serde_json::from_str(&read(&openai_auth_path)).expect("openai auth");
    assert_eq!(
        openai_json,
        json!({
            "provider": "openai-responses",
            "api_key": "sk-openai-sec-111",
        })
    );

    let login_claude = run_auth(
        &["auth", "login", "anthropic", "--account", "claude-work"],
        Some("sk-ant-sec-222\n"),
    );
    assert!(
        login_claude.status.success(),
        "{}",
        String::from_utf8_lossy(&login_claude.stderr)
    );
    let claude_json: Value =
        serde_json::from_str(&read(&config_dir.join("accounts/claude-work/auth.json")))
            .expect("claude auth");
    assert_eq!(
        claude_json,
        json!({
            "provider": "anthropic",
            "api_key": "sk-ant-sec-222",
        })
    );

    let login_or = run_auth(&["auth", "login", "openrouter"], Some("sk-or-sec-333\n"));
    assert!(login_or.status.success());

    let bad_provider = run_auth(&["auth", "login", "gemini"], Some("k\n"));
    assert_eq!(bad_provider.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_provider.stderr).contains("unknown provider"));

    let bad_account = run_auth(
        &["auth", "login", "openai", "--account", "Bad_Upper"],
        Some("k\n"),
    );
    assert_eq!(bad_account.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_account.stderr).contains("account name"));

    let bad_flag_combo = run_auth(
        &["auth", "login", "openai", "--client-id", "cid"],
        Some("k\n"),
    );
    assert_eq!(bad_flag_combo.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad_flag_combo.stderr)
            .contains("--client-id and --auth-base require --chatgpt"),
        "{}",
        String::from_utf8_lossy(&bad_flag_combo.stderr)
    );

    let bad_chatgpt_provider = run_auth(
        &[
            "auth",
            "login",
            "anthropic",
            "--chatgpt",
            "--client-id",
            "cid",
        ],
        None,
    );
    assert_eq!(bad_chatgpt_provider.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_chatgpt_provider.stderr).contains("--chatgpt"));

    let bad_key = run_auth(&["auth", "login", "openai"], Some("bad key with spaces\n"));
    assert_eq!(bad_key.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_key.stderr).contains("printable ASCII"));

    let oauth_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock oauth");
    let oauth_port = oauth_listener.local_addr().expect("oauth addr").port();
    let (token_tx, token_rx) = mpsc::channel::<BTreeMap<String, String>>();
    std::thread::spawn(move || {
        let (stream, _) = oauth_listener.accept().expect("accept token post");
        let mut reader = BufReader::new(stream.try_clone().expect("clone oauth stream"));
        let mut request_line = String::new();
        reader.read_line(&mut request_line).expect("read req line");
        assert_eq!(
            request_line.trim(),
            "POST /api/accounts/oauth/token HTTP/1.1"
        );
        let mut content_length = 0_usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read header");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, val)) = trimmed.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = val.trim().parse().expect("content-length");
            }
        }
        let mut body = vec![0_u8; content_length];
        reader.read_exact(&mut body).expect("read token form");
        let body_str = String::from_utf8(body).expect("utf8 form");
        let mut form = BTreeMap::new();
        for pair in body_str.split('&') {
            let (k, v) = pair.split_once('=').expect("form pair");
            form.insert(test_url_decode(k), test_url_decode(v));
        }
        token_tx.send(form).expect("send form");
        let reply_body = json!({
            "access_token": "at-pkce-sec-444",
            "refresh_token": "rt-pkce-sec-555",
            "expires_in": 3600,
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            reply_body.len(),
            reply_body
        );
        let mut writer = stream;
        writer.write_all(response.as_bytes()).expect("write token");
        writer.flush().expect("flush token");
    });

    let mut oauth_child = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .args([
            "auth",
            "login",
            "openai",
            "--account",
            "chatgpt-pkce",
            "--chatgpt",
            "--client-id",
            "client-pkce-1",
            "--auth-base",
            &format!("http://127.0.0.1:{oauth_port}"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn chatgpt login");

    let stderr_pipe = oauth_child.stderr.take().expect("stderr pipe");
    let mut stderr_reader = BufReader::new(stderr_pipe);
    let authorize_url = loop {
        let mut line = String::new();
        let read_bytes = stderr_reader.read_line(&mut line).expect("read stderr");
        assert!(read_bytes > 0, "oauth login exited before printing URL");
        let trimmed = line.trim();
        if trimmed.starts_with("http://127.0.0.1:") {
            break trimmed.to_owned();
        }
    };
    let (_, query_str) = authorize_url.split_once('?').expect("authorize query");
    let mut auth_params = BTreeMap::new();
    for pair in query_str.split('&') {
        let (k, v) = pair.split_once('=').expect("query kv");
        auth_params.insert(test_url_decode(k), test_url_decode(v));
    }
    assert_eq!(
        auth_params.get("response_type").map(String::as_str),
        Some("code")
    );
    assert_eq!(
        auth_params.get("client_id").map(String::as_str),
        Some("client-pkce-1")
    );
    assert_eq!(
        auth_params.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    let redirect_uri = auth_params.get("redirect_uri").expect("redirect_uri");
    let state = auth_params.get("state").expect("state");
    let challenge = auth_params.get("code_challenge").expect("code_challenge");
    let cb_addr = redirect_uri
        .strip_prefix("http://")
        .expect("http redirect")
        .split('/')
        .next()
        .expect("callback host:port");

    let mut cb_stream = TcpStream::connect(cb_addr).expect("connect callback");
    write!(
        cb_stream,
        "GET /auth/callback?code=code-xyz-987&state={state} HTTP/1.1\r\nHost: {cb_addr}\r\nConnection: close\r\n\r\n"
    )
    .expect("write callback get");
    let mut cb_response = String::new();
    cb_stream
        .read_to_string(&mut cb_response)
        .expect("read callback response");
    assert!(
        cb_response.starts_with("HTTP/1.1 200 OK\r\n"),
        "{cb_response}"
    );
    assert!(
        cb_response.ends_with("Sign-in complete; you may close this tab."),
        "{cb_response}"
    );

    let oauth_status = exited(&mut oauth_child);
    assert!(oauth_status.success());

    let token_form = token_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("token form received");
    assert_eq!(
        token_form.get("grant_type").map(String::as_str),
        Some("authorization_code")
    );
    assert_eq!(
        token_form.get("client_id").map(String::as_str),
        Some("client-pkce-1")
    );
    assert_eq!(
        token_form.get("code").map(String::as_str),
        Some("code-xyz-987")
    );
    assert_eq!(token_form.get("redirect_uri"), Some(redirect_uri));
    assert_eq!(
        token_form.get("resource").map(String::as_str),
        Some("https://api.openai.com/v1")
    );
    let verifier = token_form.get("code_verifier").expect("code_verifier");
    let computed_challenge = test_base64url_nopad(&agent::sha256(verifier.as_bytes()));
    assert_eq!(&computed_challenge, challenge);

    let pkce_path = config_dir.join("accounts/chatgpt-pkce/auth.json");
    assert_eq!(
        std::fs::metadata(&pkce_path)
            .expect("pkce meta")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let pkce_json: Value = serde_json::from_str(&read(&pkce_path)).expect("pkce json");
    assert_eq!(pkce_json["provider"], "openai-responses");
    assert_eq!(pkce_json["access_token"], "at-pkce-sec-444");
    assert_eq!(pkce_json["refresh_token"], "rt-pkce-sec-555");
    assert_eq!(pkce_json["client_id"], "client-pkce-1");
    assert!(pkce_json["expires_at"].as_i64().unwrap_or(0) > 1_700_000_000);

    std::fs::create_dir_all(config_dir.join("accounts/expired-key")).expect("mkdir expired-key");
    std::fs::write(
        config_dir.join("accounts/expired-key/auth.json"),
        json!({
            "provider": "anthropic",
            "api_key": "sk-expired-sec-666",
            "expires_at": 1,
        })
        .to_string(),
    )
    .expect("write expired-key");

    std::fs::create_dir_all(config_dir.join("accounts/refresh-oauth"))
        .expect("mkdir refresh-oauth");
    std::fs::write(
        config_dir.join("accounts/refresh-oauth/auth.json"),
        json!({
            "provider": "openai-responses",
            "access_token": "at-exp-sec-777",
            "refresh_token": "rt-exp-sec-888",
            "client_id": "cid",
            "expires_at": 1,
        })
        .to_string(),
    )
    .expect("write refresh-oauth");

    std::fs::create_dir_all(config_dir.join("accounts/mixed-broken")).expect("mkdir mixed-broken");
    std::fs::write(
        config_dir.join("accounts/mixed-broken/auth.json"),
        json!({
            "provider": "openai-responses",
            "api_key": "sk-mix-sec-999",
            "access_token": "at-mix-sec-000",
        })
        .to_string(),
    )
    .expect("write mixed-broken");

    std::fs::create_dir_all(config_dir.join("legacy-flat")).expect("mkdir legacy-flat");
    std::fs::write(
        config_dir.join("legacy-flat/auth.json"),
        json!({
            "provider": "anthropic",
            "api_key": "sk-legacy-sec-abc",
        })
        .to_string(),
    )
    .expect("write legacy-flat");

    std::fs::create_dir_all(config_dir.join("claude-legacy")).expect("mkdir claude-legacy");
    std::fs::write(
        config_dir.join("claude-legacy/auth.json"),
        json!({
            "api_key": "sk-claude-legacy-sec-def",
        })
        .to_string(),
    )
    .expect("write claude-legacy");

    std::fs::create_dir_all(config_dir.join("anthropic-old-oauth"))
        .expect("mkdir anthropic-old-oauth");
    std::fs::write(
        config_dir.join("anthropic-old-oauth/auth.json"),
        json!({
            "access_token": "at-ant-old-sec-ghi",
        })
        .to_string(),
    )
    .expect("write anthropic-old-oauth");

    let listed = run_auth(&["auth", "list"], None);
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let list_out = String::from_utf8_lossy(&listed.stdout);
    for secret in [
        "sk-openai-sec-111",
        "sk-ant-sec-222",
        "sk-or-sec-333",
        "at-pkce-sec-444",
        "rt-pkce-sec-555",
        "sk-expired-sec-666",
        "at-exp-sec-777",
        "rt-exp-sec-888",
        "sk-mix-sec-999",
        "at-mix-sec-000",
        "sk-legacy-sec-abc",
        "sk-claude-legacy-sec-def",
        "at-ant-old-sec-ghi",
    ] {
        assert!(
            !list_out.contains(secret),
            "secret leaked in auth list: {list_out}"
        );
    }
    assert_eq!(
        list_out,
        concat!(
            "anthropic-old-oauth\tanthropic\toauth\tinvalid\n",
            "chatgpt-pkce\topenai-responses\toauth\tvalid\n",
            "claude-legacy\tanthropic\tapi_key\tvalid\n",
            "claude-work\tanthropic\tapi_key\tvalid\n",
            "expired-key\tanthropic\tapi_key\texpired\n",
            "legacy-flat\tanthropic\tapi_key\tvalid\n",
            "mixed-broken\topenai-responses\tapi_key\tinvalid\n",
            "openai\topenai-responses\tapi_key\tvalid\n",
            "openrouter\topenrouter\tapi_key\tvalid\n",
            "refresh-oauth\topenai-responses\toauth\trefreshable\n",
        )
    );

    let removed = run_auth(&["auth", "remove", "claude-work"], None);
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(!config_dir.join("accounts/claude-work").exists());

    let remove_missing = run_auth(&["auth", "remove", "claude-work"], None);
    assert_eq!(remove_missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&remove_missing.stderr).contains("does not exist"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn builtin_agent_subcommand_scaffolding_progressive_defaults_relative_paths_and_openai_api_key() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("the tests' directory")
        .join(format!(
            "scaffold-defaults-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
    let config_dir = root.join("smenos-cfg");
    std::fs::create_dir_all(&root).expect("create root");

    let usage_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["agent"])
        .output()
        .expect("run smenos agent");
    assert_eq!(usage_out.status.code(), Some(2));

    let missing_session_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["agent", "run", "./no-such-session"])
        .output()
        .expect("run smenos agent run");
    assert_eq!(missing_session_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing_session_out.stderr).starts_with("agent: "),
        "{}",
        String::from_utf8_lossy(&missing_session_out.stderr)
    );

    for (sub, objective_flag, expected_kind) in [
        ("pkg-single", None, "single-direction"),
        ("pkg-pareto", Some("pareto-frontier"), "pareto-frontier"),
        ("pkg-catalog", Some("catalog"), "catalog"),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_smenos"));
        cmd.env("SMENOS_CONFIG_DIR", &config_dir)
            .current_dir(&root)
            .args(["init-package", &format!("./{sub}")]);
        if let Some(obj) = objective_flag {
            cmd.args(["--objective", obj]);
        }
        let out = cmd.output().expect("init-package");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let judge_val: Value =
            serde_json::from_str(&read(&root.join(sub).join("judge.json"))).expect("judge.json");
        assert_eq!(judge_val["sandbox"], "bwrap");
        assert_eq!(judge_val["time_limit_seconds"], 30);
        assert_eq!(judge_val["memory_bytes"], 536_870_912_u64);
        assert_eq!(judge_val["objective"]["kind"], expected_kind);
        assert!(root.join(sub).join("problem.md").is_file());
        assert!(root.join(sub).join("judge/judge.py").is_file());
    }

    let dup_pkg = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["init-package", "./pkg-single"])
        .output()
        .expect("dup init-package");
    assert_eq!(dup_pkg.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&dup_pkg.stderr).contains("already exists"));

    let init_ant = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["init", "./run-ant", "--package", "./pkg-single"])
        .output()
        .expect("init anthropic default");
    assert!(
        init_ant.status.success(),
        "{}",
        String::from_utf8_lossy(&init_ant.stderr)
    );
    let ant_cfg: Value =
        serde_json::from_str(&read(&root.join("run-ant/config.json"))).expect("ant config");
    assert_eq!(ant_cfg.as_object().expect("obj").len(), 7);
    assert_eq!(
        ant_cfg["package"],
        root.join("pkg-single").display().to_string()
    );
    assert_eq!(ant_cfg["provider"], "anthropic");
    assert_eq!(ant_cfg["model"], "claude-opus-4-6");
    assert_eq!(ant_cfg["agents"], 4);
    assert_eq!(ant_cfg["minutes"], 30.0);
    assert_eq!(ant_cfg["budget_dollars"], 25.0);
    assert_eq!(
        ant_cfg["prices"],
        json!({"input": 5.0, "cached_input": 0.5, "output": 25.0})
    );

    let dup_init = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["init", "./run-ant", "--package", "./pkg-single"])
        .output()
        .expect("dup init");
    assert_eq!(dup_init.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&dup_init.stderr).contains("already exists"));

    let init_or = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args([
            "init",
            "./run-or",
            "--package",
            "./pkg-pareto",
            "--provider",
            "openrouter",
            "--account",
            "or-team",
        ])
        .output()
        .expect("init openrouter");
    assert!(init_or.status.success());
    let or_cfg: Value =
        serde_json::from_str(&read(&root.join("run-or/config.json"))).expect("or config");
    assert_eq!(or_cfg.as_object().expect("obj").len(), 8);
    assert_eq!(or_cfg["provider"], "openrouter");
    assert_eq!(or_cfg["model"], "openai/gpt-5");
    assert_eq!(or_cfg["account"], "or-team");

    let mut login_child = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .args(["auth", "login", "openai"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn auth login openai");
    login_child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"sk-static-openai-e2e\n")
        .expect("write key");
    assert!(
        login_child
            .wait_with_output()
            .expect("wait login")
            .status
            .success()
    );

    let init_oai = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args([
            "init",
            "./runs/live-oai",
            "--package",
            "./pkg-single",
            "--provider",
            "openai-responses",
            "--agents",
            "1",
            "--minutes",
            "1",
            "--budget-dollars",
            "5",
        ])
        .output()
        .expect("init openai");
    assert!(
        init_oai.status.success(),
        "{}",
        String::from_utf8_lossy(&init_oai.stderr)
    );

    let sse_turn_1 = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "call_id": "call_sub_1",
                "name": "bash",
                "arguments": json!({
                    "command": "printf '{\"value\": 42.5}\\n' > solution.json && s=$(submit solution.json) && until results | grep -q \"^$s\t\"; do sleep 0.02; done && results"
                }).to_string(),
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 100,
                    "input_tokens_details": { "cached_tokens": 0 },
                    "output_tokens": 25,
                }
            }
        })
    );
    let sse_turn_2 = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Submitted value 42.5." }],
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 140,
                    "input_tokens_details": { "cached_tokens": 50 },
                    "output_tokens": 12,
                }
            }
        })
    );

    let model_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock openai");
    let model_port = model_listener.local_addr().expect("addr").port();
    let seen_auth = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let seen_auth_bg = Arc::clone(&seen_auth);
    std::thread::spawn(move || {
        for (stream, sse_body) in model_listener
            .incoming()
            .flatten()
            .zip(vec![sse_turn_1, sse_turn_2])
        {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0_usize;
            let mut auth_header = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, val)) = trimmed.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = val.trim().parse().unwrap_or(0);
                    } else if name.eq_ignore_ascii_case("authorization") {
                        auth_header = Some(val.trim().to_owned());
                    }
                }
            }
            if content_length > 0 {
                let mut body = vec![0_u8; content_length];
                let _ = reader.read_exact(&mut body);
            }
            seen_auth_bg
                .lock()
                .expect("lock")
                .push((req_line.trim().to_owned(), auth_header));
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            let mut writer = stream;
            let _ = writer.write_all(resp.as_bytes());
            let _ = writer.flush();
        }
    });

    let run_dir = root.join("runs/live-oai");
    let mut minimal_cfg: Value =
        serde_json::from_str(&read(&run_dir.join("config.json"))).expect("read oai cfg");
    minimal_cfg
        .as_object_mut()
        .expect("cfg obj")
        .remove("provider");
    minimal_cfg["package"] = json!("../../pkg-single");
    minimal_cfg["api_base"] = json!(format!("http://127.0.0.1:{model_port}/v1"));
    minimal_cfg["continue_minutes_min"] = json!(999.0);
    std::fs::write(run_dir.join("config.json"), minimal_cfg.to_string()).expect("write minimal");

    let run_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["run", "./runs/live-oai"])
        .output()
        .expect("run minimal smenos");
    assert!(
        run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_out.stdout),
        "smenos: the run ended: agents_finished\n"
    );

    let embedded_prompt = include_str!("../../../agent/prompt.md");
    assert_eq!(
        read(&run_dir.join("parts/1/agent_prompt.md")),
        embedded_prompt
    );
    let snap_cfg: Value =
        serde_json::from_str(&read(&run_dir.join("parts/1/snapshot.json"))).expect("part snapshot");
    assert!(snap_cfg.get("auth_file").is_none());
    assert!(snap_cfg.get("auth_base").is_none());
    assert!(snap_cfg.get("account").is_none());
    assert_eq!(snap_cfg["sandbox"], "bwrap");
    assert_eq!(snap_cfg["roles_and_agents"][0]["reasoning_effort"], "high");
    assert_eq!(snap_cfg["restarts_max"], 3);
    assert_eq!(snap_cfg["judge_concurrency"], 1);
    let agent_snap: Value =
        serde_json::from_str(&read(&run_dir.join("agents/1/config.json"))).expect("agent config");
    assert_eq!(agent_snap["bash_timeout_seconds"], 120);
    assert_eq!(agent_snap["bash_timeout_seconds_max"], 300);
    assert_eq!(agent_snap["bash_output_bytes_max"], 40000);
    assert_eq!(agent_snap["context_window_tokens"], 272000);
    assert_eq!(agent_snap["model_call_seconds_max"], 900);
    assert_eq!(agent_snap["retries"], 3);
    assert_eq!(agent_snap["retry_wait_seconds"], 10);
    assert_eq!(agent_snap["refusals_max"], 3);

    let record_sol: Value =
        serde_json::from_str(&read(&run_dir.join("record/solution.json"))).expect("record");
    assert_eq!(record_sol["value"], 42.5);

    let seen = seen_auth.lock().expect("lock seen");
    assert_eq!(seen.len(), 2);
    for (req_line, auth) in seen.iter() {
        assert_eq!(req_line, "POST /v1/responses HTTP/1.1");
        assert_eq!(auth.as_deref(), Some("Bearer sk-static-openai-e2e"));
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn config_account_conflicts_missing_login_mixed_oauth_tilde_paths_and_role_switch_defaults() {
    let both_top = Swarm::new(&["exit 0"])
        .with("account", json!("openai"))
        .refused();
    assert!(
        both_top.contains("cannot set both account and auth_file"),
        "{both_top}"
    );

    let role_swarm = Swarm::new(&["exit 0", "exit 0"]);
    let role_auth = role_swarm.root.join("auth/auth.json");
    let both_role = role_swarm
        .with(
            "roles",
            json!([
                {
                    "name": "worker",
                    "count": 2,
                    "account": "openai",
                    "auth_file": role_auth,
                }
            ]),
        )
        .refused();
    assert!(
        both_role.contains("cannot set both account and auth_file"),
        "{both_role}"
    );

    let proxy_swarm = Swarm::new(&["exit 0"]);
    let proxy_auth = proxy_swarm.root.join("auth/auth.json");
    let both_proxy = proxy_swarm
        .judge_json(json!({
            "sandbox": "bwrap",
            "command": JUDGE,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        }))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openai-responses",
                    "api_base": "http://127.0.0.1:9/v1",
                    "account": "openai",
                    "auth_file": proxy_auth,
                }
            }),
        )
        .refused();
    assert!(
        both_proxy.contains("cannot set both account and auth_file"),
        "{both_proxy}"
    );

    let mut missing_acct = Swarm::new(&["exit 0"]).with("account", json!("missing-team"));
    missing_acct
        .config
        .as_object_mut()
        .expect("cfg obj")
        .remove("auth_file");
    let missing_err = missing_acct.refused();
    assert!(
        missing_err.contains("smenos auth login openai --account missing-team"),
        "{missing_err}"
    );

    let mixed_swarm = Swarm::new(&[r#"python3 -c '
import json, socket
sock_path = json.load(open("../config.json"))["proxy_socket"]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall(b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
chunks = []
while True:
    d = s.recv(4096)
    if not d:
        break
    chunks.append(d)
s.close()
open("proxy_mixed_err.txt", "w").write(b"".join(chunks).decode("utf-8", "replace"))
'
exit 1"#])
        .with("sandbox", json!("bwrap"))
        .with("api_base", json!("http://127.0.0.1:9/v1"));
    std::fs::write(
        mixed_swarm.root.join("auth/auth.json"),
        json!({
            "provider": "openai-responses",
            "api_key": "sk-123",
            "access_token": "at-456",
        })
        .to_string(),
    )
    .expect("write mixed auth");
    mixed_swarm.ended("agents_ended");
    let mixed_err = read(&mixed_swarm.work(1, "proxy_mixed_err.txt"));
    assert!(mixed_err.starts_with("HTTP/1.1 401"), "{mixed_err}");
    assert!(
        mixed_err.contains("mixes api_key with OAuth fields"),
        "{mixed_err}"
    );

    let role_missing_model = Swarm::new(&["exit 0"])
        .with(
            "roles",
            json!([
                {
                    "name": "claude-slot",
                    "count": 1,
                    "provider": "anthropic",
                }
            ]),
        )
        .refused();
    assert!(
        role_missing_model.contains("switches provider to \"anthropic\" without model"),
        "{role_missing_model}"
    );

    let mut tilde_and_role = Swarm::new(&[
        "echo 9 > answer; submit answer; await judged 1; echo done > ../result.md; exit 0",
    ])
    .with("continue_minutes_min", json!(999.0));
    let fake_home = tilde_and_role.root.join("fake-home");
    std::fs::create_dir_all(fake_home.join("pkg")).expect("mkdir fake_home pkg");
    std::fs::write(fake_home.join("pkg/problem.md"), PROBLEM).expect("write problem");
    std::fs::write(
        fake_home.join("pkg/judge.json"),
        json!({
            "command": JUDGE,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        })
        .to_string(),
    )
    .expect("write judge");
    std::fs::write(fake_home.join("principle.md"), "Verify every claim.\n")
        .expect("write principle");
    std::fs::write(fake_home.join("role-brief.md"), "Focus on bounds.\n").expect("write brief");
    let cfg_dir = tilde_and_role.root.join("smenos-config");
    std::fs::create_dir_all(cfg_dir.join("anthropic")).expect("mkdir legacy anthropic");
    std::fs::write(
        cfg_dir.join("anthropic/auth.json"),
        json!({"provider": "anthropic", "api_key": "sk-ant-legacy"}).to_string(),
    )
    .expect("write legacy anthropic auth");

    tilde_and_role
        .config
        .as_object_mut()
        .expect("cfg obj")
        .remove("auth_file");
    tilde_and_role.config["package"] = json!("~/pkg");
    tilde_and_role.config["operating_principle"] = json!("~/principle.md");
    tilde_and_role.config["roles"] = json!([
        {
            "name": "claude-slot",
            "count": 1,
            "provider": "anthropic",
            "model": "claude-opus-4-6",
            "brief": "~/role-brief.md",
        }
    ]);
    tilde_and_role.config_write();
    let tilde_out = tilde_and_role
        .command("run")
        .env("HOME", &fake_home)
        .output()
        .expect("run tilde swarm");
    assert!(
        tilde_out.status.success(),
        "{}",
        String::from_utf8_lossy(&tilde_out.stderr)
    );
    let agent_cfg: Value =
        serde_json::from_str(&read(&tilde_and_role.run.join("agents/1/config.json")))
            .expect("agent 1 config");
    assert_eq!(agent_cfg["provider"], "anthropic");
    assert_eq!(agent_cfg["api_base"], "https://api.anthropic.com/v1");
    assert_eq!(agent_cfg["max_output_tokens"], 32768);
    assert_eq!(
        agent_cfg["auth_file"],
        cfg_dir.join("anthropic/auth.json").display().to_string()
    );
}

#[test]
fn smenos_stop_status_json_and_live_replace_account() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock proxy upstream");
    let port = listener.local_addr().expect("addr").port();
    let seen_tokens = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen_tokens);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0_usize;
            let mut auth_val = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, val)) = trimmed.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = val.trim().parse().unwrap_or(0);
                    } else if name.eq_ignore_ascii_case("authorization") {
                        auth_val = val.trim().to_owned();
                    }
                }
            }
            if content_length > 0 {
                let mut discard = vec![0_u8; content_length];
                let _ = reader.read_exact(&mut discard);
            }
            seen_bg.lock().expect("lock").push(auth_val.clone());
            let body = format!("{{\"seen\":{auth_val:?}}}");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let mut writer = stream;
            let _ = writer.write_all(resp.as_bytes());
            let _ = writer.flush();
        }
    });

    let probe_py = r#"python3 -c '
import json, socket
sock_path = json.load(open("../config.json"))["proxy_socket"]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
req = b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
s.sendall(req)
chunks = []
while True:
    d = s.recv(4096)
    if not d:
        break
    chunks.append(d)
s.close()
raw = b"".join(chunks).decode("utf-8", "replace")
body = raw.split("\r\n\r\n", 1)[1]
open("proxy_reply.json", "w").write(body)
'"#;

    let agent1_script =
        format!("{probe_py}\ncp proxy_reply.json answer\nsubmit answer >/dev/null\nidle");
    let swarm = Swarm::new(&[&agent1_script])
        .with("sandbox", json!("bwrap"))
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
        .judge_json(json!({
            "command": r#"v=$(cat answer)
case "$v" in
  *sk-acct-one*) echo '{"valid":true,"measure":10,"notes":"acct1"}' ;;
  *sk-acct-two*)
    touch "$PACKAGE/acct2-judging"
    until [ -e "$PACKAGE/open-acct2" ]; do sleep 0.02; done
    echo '{"valid":true,"measure":5,"notes":"acct2"}'
    ;;
  *) echo '{"valid":false,"notes":"unexpected"}' ;;
esac"#,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 60,
            "memory_bytes": 67108864,
        }));

    let cfg_dir = swarm.root.join("smenos-config");
    std::fs::create_dir_all(cfg_dir.join("accounts/acct-one")).expect("mkdir acct-one");
    std::fs::write(
        cfg_dir.join("accounts/acct-one/auth.json"),
        json!({"provider": "openai-responses", "api_key": "sk-acct-one"}).to_string(),
    )
    .expect("write acct-one");
    std::fs::create_dir_all(cfg_dir.join("accounts/acct-two")).expect("mkdir acct-two");
    std::fs::write(
        cfg_dir.join("accounts/acct-two/auth.json"),
        json!({"provider": "openai-responses", "api_key": "sk-acct-two"}).to_string(),
    )
    .expect("write acct-two");

    let mut swarm = swarm.with("account", json!("acct-one"));
    swarm
        .config
        .as_object_mut()
        .expect("cfg obj")
        .remove("auth_file");

    let child = swarm.spawn();
    wait_for("submission 1 judged with acct-one", || {
        swarm.run.join("results/1/1.json").exists()
    });
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("1", 1)["measure"], 10.0);

    let live_json_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .current_dir(&swarm.root)
        .args(["status", "./run", "--json"])
        .output()
        .expect("status --json live");
    assert!(
        live_json_out.status.success(),
        "{}",
        String::from_utf8_lossy(&live_json_out.stderr)
    );
    let live_stdout = String::from_utf8(live_json_out.stdout).expect("utf8 status json");
    assert_eq!(live_stdout.lines().count(), 1, "{live_stdout}");
    let live_val: Value = serde_json::from_str(live_stdout.trim()).expect("parse live json");
    assert_eq!(live_val["state"], "running");
    assert!(live_val.get("ended_reason").is_none());
    assert_eq!(live_val["part"], 1);
    assert_eq!(live_val["budget_dollars"], BUDGET_DOLLARS);
    assert_eq!(live_val["objective"]["kind"], "single-direction");
    assert_eq!(live_val["objective"]["record"]["measure"], 10.0);
    assert_eq!(live_val["submissions"]["total"], 1);
    assert_eq!(live_val["submissions"]["valid"], 1);
    assert_eq!(live_val["agents"][0]["id"], 1);
    assert_eq!(live_val["agents"][0]["state"], "running");
    assert_eq!(live_val["agents"][0]["leg"], 1);
    assert!(live_val["agents"][0]["idle_seconds"].is_u64());

    let replace_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .current_dir(&swarm.root)
        .args(["replace", "./run", "1", "--account", "acct-two"])
        .output()
        .expect("replace --account");
    assert!(
        replace_out.status.success(),
        "{}",
        String::from_utf8_lossy(&replace_out.stderr)
    );

    wait_for("replaced agent submitted using acct-two", || {
        swarm.package.join("acct2-judging").exists()
    });
    {
        let tokens = seen_tokens.lock().expect("lock tokens");
        assert_eq!(
            tokens.as_slice(),
            ["Bearer sk-acct-one", "Bearer sk-acct-two"]
        );
    }

    let stop_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .current_dir(&swarm.root)
        .args(["stop", "./run"])
        .output()
        .expect("smenos stop");
    assert!(
        stop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&stop_out.stdout),
        format!("smenos: stopping run {}\n", swarm.run.display())
    );
    std::fs::write(swarm.package.join("open-acct2"), "").expect("open acct2");

    let run_finished = finished(child);
    assert!(
        run_finished.status.success(),
        "{}",
        String::from_utf8_lossy(&run_finished.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_finished.stdout),
        "smenos: the run ended: interrupted\n"
    );
    assert_eq!(swarm.end()["reason"], "interrupted");

    let stop_inactive = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .current_dir(&swarm.root)
        .args(["stop", "./run"])
        .output()
        .expect("smenos stop inactive");
    assert_eq!(stop_inactive.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&stop_inactive.stderr).contains("is not active"),
        "{}",
        String::from_utf8_lossy(&stop_inactive.stderr)
    );

    let ended_json_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .current_dir(&swarm.root)
        .args(["status", "./run", "--json"])
        .output()
        .expect("status --json ended");
    assert!(ended_json_out.status.success());
    let ended_val: Value =
        serde_json::from_str(String::from_utf8_lossy(&ended_json_out.stdout).trim())
            .expect("parse ended json");
    assert_eq!(ended_val["state"], "ended");
    assert_eq!(ended_val["ended_reason"], "interrupted");
    assert_eq!(ended_val["objective"]["record"]["measure"], 5.0);
    assert_eq!(ended_val["submissions"]["valid"], 2);
    assert_eq!(ended_val["agents"][0]["leg"], 2);

    let drain_stop = Swarm::new(&[r#"echo "3" > answer; submit answer; idle"#]).judge_json(json!({
        "command": r#"if [ -e "$PACKAGE/judge-limit" ]; then echo quota >&2; exit 3; fi
touch "$PACKAGE/started-drain-gate"
until [ -e "$PACKAGE/open-drain-gate" ]; do sleep 0.02; done
echo '{"valid":true,"measure":3,"notes":"ok"}'"#,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 60,
        "memory_bytes": 67108864,
    }));
    std::fs::write(drain_stop.package.join("judge-limit"), "1").expect("arm judge limit");
    drain_stop.ended("judge_usage_limit");
    std::fs::remove_file(drain_stop.package.join("judge-limit")).expect("disarm judge limit");

    let drain_child = drain_stop.start("drain");
    wait_for("drain judge started and control.sock ready", || {
        drain_stop.package.join("started-drain-gate").exists()
            && drain_stop.run.join("control.sock").exists()
    });
    let stop_drain_out = drain_stop.command("stop").output().expect("stop drain");
    assert!(
        stop_drain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_drain_out.stderr)
    );
    std::fs::write(drain_stop.package.join("open-drain-gate"), "").expect("open drain gate");
    let drain_finished = finished(drain_child);
    assert!(
        drain_finished.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_finished.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain_finished.stdout),
        "smenos: the run ended: interrupted\n"
    );
}
