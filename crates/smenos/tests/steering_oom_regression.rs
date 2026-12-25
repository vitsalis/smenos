mod steering_reliability_support;

use serde_json::{Value, json};
use std::io::Write;
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::process::{Command, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use steering_reliability_support::{
    DEFAULT_MEMORY_BYTES, Harness, JUDGE_TIME_LIMIT_SECONDS, exited, finished, mkfifo, must,
    next_temp_dir, pause_poll, read_http_json_body, read_text, release_fifo_async, wait_for,
    write_openai_sse_response,
};

#[test]
fn dev_zero_symlinks_and_multi_mib_output_are_isolated_across_run_status_agent_and_continue() {
    let mut probe = must(Command::new("true").spawn(), "spawn probe");
    assert!(exited(&mut probe).success());
    pause_poll();

    let harness = Harness::new(&[
        r#"
if [ -f "$ROOT/part2_clean" ]; then
    echo 2 > answer
    submit answer > /dev/null || exit 2
    until [ -f "$SMENOS_RUN/results/1/2.json" ]; do :; done
    printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
    exit 1
fi
count_file="$session/home/starts"
n=0
if [ -f "$count_file" ]; then n=$(cat "$count_file"); fi
n=$((n + 1))
echo "$n" > "$count_file"
if [ "$n" -eq 1 ]; then
    dd if=/dev/zero bs=65536 count=64 2>/dev/null | tr '\0' 'x' >&2
    printf '\ntail-marker-after-4mib\n' >&2
    exit 1
fi
rm -rf "$session/journal.jsonl" "$session/output" "$session/task.md" "$session/inbox"
ln -s /dev/zero "$session/journal.jsonl"
ln -s /dev/zero "$session/output"
ln -s /dev/zero "$session/task.md"
ln -s /dev/zero "$session/inbox"
exit 1
"#,
        r#"
if [ -f "$ROOT/part2_clean" ]; then
    printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
    exit 1
fi
read _ < "$ROOT/slot2_go.fifo"
echo 3 > answer
submit answer > /dev/null || exit 2
until [ -f "$SMENOS_RUN/results/2/1.json" ]; do :; done
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#,
    ]);
    let slot2_go = harness.root.join("slot2_go.fifo");
    mkfifo(&slot2_go);

    let child = harness.spawn();
    wait_for(
        "slot 1 isolated after 4 MiB output + /dev/zero symlinks",
        || {
            harness
                .events_named("agent_exit")
                .iter()
                .any(|ev| ev["agent"] == 1 && ev["then"] == "ended")
        },
    );

    let first_exit = &harness.events_named("agent_exit")[0];
    assert_eq!(first_exit["output_last_line"], "tail-marker-after-4mib");
    assert!(!harness.events_named("agent_journal_rejected").is_empty());

    let live_status = harness.status_json_on(&harness.run);
    assert!(
        live_status["agents"][0]["output"]
            .as_str()
            .unwrap_or("")
            .contains("not a regular file"),
        "expected per-slot non-regular journal diagnostic on slot 1, got: {live_status}"
    );
    assert_eq!(live_status["agents"][1]["state"], "running");

    let join = release_fifo_async(&slot2_go);
    let out = finished(child);
    let _ = join.join();
    assert!(
        out.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(harness.result_json("2", 1)["verdict"], "valid");
    assert_eq!(harness.result_json("2", 1)["measure"], 3.0);

    let cont_tampered = must(
        harness.command("continue").stdin(Stdio::null()).output(),
        "continue on /dev/zero tampered slot 1",
    );
    assert_eq!(cont_tampered.status.code(), Some(1));

    let rep_clean = must(
        harness.command("replace").arg("1").output(),
        "offline replace tampered slot 1",
    );
    assert!(
        rep_clean.status.success(),
        "replace failed: {}",
        String::from_utf8_lossy(&rep_clean.stderr)
    );
    let post_rep_status = harness.status_json_on(&harness.run);
    assert_eq!(post_rep_status["agents"][1]["valid"], 1);
    assert!(
        post_rep_status["agents"][0]["state"]
            .as_str()
            .unwrap_or("")
            .contains("session fault")
    );
    must(
        std::fs::write(harness.root.join("part2_clean"), "1\n"),
        "mark part2_clean",
    );
    let cont_clean = finished(harness.spawn_subcommand("continue"));
    assert!(
        cont_clean.status.success(),
        "continue after replace failed: {}",
        String::from_utf8_lossy(&cont_clean.stderr)
    );
    assert_eq!(harness.result_json("1", 2)["verdict"], "valid");
    assert_eq!(harness.result_json("1", 2)["measure"], 2.0);

    for target_file in ["journal.jsonl", "task.md", "transcript.json", "inbox"] {
        let sess = next_temp_dir("agent-devzero");
        for sub in ["inbox", "state", "work"] {
            must(std::fs::create_dir_all(sess.join(sub)), "mkdir sub");
        }
        let fake_auth = sess.join("auth.json");
        must(
            std::fs::write(
                &fake_auth,
                r#"{"provider":"openai-responses","api_key":"sk-test"}"#,
            ),
            "write auth",
        );
        must(
            std::fs::write(
                sess.join("config.json"),
                json!({
                    "provider": "openai-responses",
                    "model": "gpt-5",
                    "reasoning_effort": "low",
                    "workdir": "work",
                    "auth_file": "auth.json",
                    "api_base": "http://127.0.0.1:9/v1",
                    "context_window_tokens": 128000,
                    "bash_timeout_seconds": 10,
                    "bash_timeout_seconds_max": 30,
                    "bash_output_bytes_max": 4096
                })
                .to_string(),
            ),
            "write session config",
        );
        must(
            std::fs::write(sess.join("prompt.md"), "Prompt.\n"),
            "write prompt",
        );
        must(
            std::fs::write(sess.join("task.md"), "Task.\n"),
            "write task",
        );
        let victim = sess.join(target_file);
        let _ = std::fs::remove_dir_all(&victim);
        let _ = std::fs::remove_file(&victim);
        must(symlink("/dev/zero", &victim), "symlink /dev/zero");
        let agent_out = must(
            Command::new(env!("CARGO_BIN_EXE_smenos"))
                .args(["agent", "run", sess.to_str().unwrap_or("")])
                .stdin(Stdio::null())
                .output(),
            "smenos agent run on /dev/zero symlink",
        );
        assert_eq!(
            agent_out.status.code(),
            Some(1),
            "expected agent run to reject /dev/zero at {target_file}"
        );
        let _ = std::fs::remove_dir_all(&sess);
    }
}

#[test]
fn host_metered_judge_spend_counts_once_across_status_results_extend_and_continue_and_test_judge_null_stdin()
 {
    let listener = must(TcpListener::bind("127.0.0.1:0"), "bind judge server");
    let addr = must(listener.local_addr(), "judge addr");
    let stop_srv = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_srv);
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            if stop_clone.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = incoming else {
                break;
            };
            let _ = read_http_json_body(&stream);
            write_openai_sse_response(&mut stream, "graded", 50_000, 10_000);
        }
    });

    let harness = Harness::new(&[r#"
if [ -f "$ROOT/part2_noop" ]; then
    printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
    exit 1
fi
echo 10 > answer
submit answer > /dev/null || exit 2
until [ -f "$SMENOS_RUN/results/1/1.json" ]; do :; done
printf '1\n' > "$ROOT/sub1_settled"
read _ < "$ROOT/finish_part1.fifo"
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#])
    .with(
        "judge_model",
        json!({
            "provider": "openai-responses",
            "model": "gpt-5-judge",
            "api_base": format!("http://{addr}"),
            "prices": { "input": 10.0, "cached_input": 1.0, "output": 20.0 }
        }),
    )
    .with("judge_budget_dollars", json!(2.0))
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "sandbox": "bwrap",
            "concurrency": 1,
            "command": "python3 \"$PACKAGE/judge/eval.py\"",
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": 134_217_728,
        },
        "referee": "relay",
    }));

    must(
        std::fs::create_dir_all(harness.package.join("judge")),
        "mkdir judge",
    );
    must(
        std::fs::write(
            harness.package.join("judge/eval.py"),
            br#"import json, os, pathlib, socket, sys
_inp = json.loads(sys.stdin.read())
val = float((pathlib.Path(os.environ["SMENOS_SUBMISSION"]) / "answer").read_text().strip())
sock_path = os.environ["SMENOS_PROXY_SOCKET"]
body = json.dumps({"model": "gpt-5-judge", "stream": True, "input": "grade"}).encode("utf-8")
req = (
    b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n"
    + f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode("ascii")
    + body
)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall(req)
raw = b""
while True:
    chunk = s.recv(4096)
    if not chunk:
        break
    raw += chunk
s.close()
assert b"200 OK" in raw.split(b"\r\n", 1)[0]
print(json.dumps({"status": "valid", "score": val, "feedback": "metered"}))
"#,
        ),
        "write judge/eval.py",
    );

    let finish_part1 = harness.root.join("finish_part1.fifo");
    mkfifo(&finish_part1);

    let child = harness.spawn();
    wait_for("sub 1 settled via judge_model proxy", || {
        harness.root.join("sub1_settled").exists()
    });
    let ext_out = must(
        harness
            .command("extend")
            .args(["--judge-budget-dollars", "5.0"])
            .output(),
        "extend --judge-budget-dollars",
    );
    assert!(
        ext_out.status.success(),
        "extend failed: {}",
        String::from_utf8_lossy(&ext_out.stderr)
    );
    let j_fin = release_fifo_async(&finish_part1);
    let out = finished(child);
    let _ = j_fin.join();
    assert!(
        out.status.success(),
        "part 1 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let st1 = harness.status_json_on(&harness.run);
    let spend1 = st1["judge_spend_dollars"].as_f64().unwrap_or(0.0);
    assert!(
        (spend1 - 0.70).abs() < 1e-9,
        "expected host-metered judge spend $0.70 counted once, got {spend1}"
    );
    assert_eq!(st1["judge_budget_dollars"], json!(5.0));

    let r1_out = must(
        harness
            .command("results")
            .args(["--id", "1", "--json"])
            .output(),
        "results --id 1 --json",
    );
    assert!(r1_out.status.success());
    let r1_json: Value = must(serde_json::from_slice(&r1_out.stdout), "parse r1");
    assert!((r1_json["spend_dollars"].as_f64().unwrap_or(0.0) - 0.70).abs() < 1e-9);

    must(
        std::fs::write(harness.root.join("part2_noop"), "1\n"),
        "mark part2_noop",
    );
    let cont_child = must(
        harness
            .command("continue")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn(),
        "spawn continue",
    );
    let out2 = finished(cont_child);
    assert!(
        out2.status.success(),
        "part 2 continue failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let st2 = harness.status_json_on(&harness.run);
    let spend2 = st2["judge_spend_dollars"].as_f64().unwrap_or(0.0);
    assert!(
        (spend2 - 0.70).abs() < 1e-9,
        "expected judge_spend_dollars to stay $0.70 after continue, got {spend2}"
    );
    stop_srv.store(true, Ordering::SeqCst);

    let tj_dir = next_temp_dir("tj-null-stdin");
    let tj_pkg = tj_dir.join("pkg");
    let tj_sub = tj_dir.join("sub");
    must(std::fs::create_dir_all(&tj_pkg), "mkdir tj_pkg");
    must(std::fs::create_dir_all(&tj_sub), "mkdir tj_sub");
    must(
        std::fs::write(tj_pkg.join("brief.md"), "Brief.\n"),
        "write brief",
    );
    must(
        std::fs::write(
            tj_pkg.join("manifest.json"),
            json!({
                "objective": { "kind": "single-direction", "direction": "lower" },
                "judge": {
                    "sandbox": "none",
                    "command": r#"python3 -c 'import json, sys; inp = json.loads(sys.stdin.read()); v = float(open("answer").read().strip()); print(json.dumps({"status": "valid", "score": v, "feedback": "id=" + str(inp["submission_id"])}))'"#,
                    "time_limit_seconds": 30,
                    "memory_bytes": DEFAULT_MEMORY_BYTES,
                }
            })
            .to_string(),
        ),
        "write tj manifest.json",
    );
    must(std::fs::write(tj_sub.join("answer"), "7\n"), "write answer");
    let tj_out = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &harness.config_dir)
            .args([
                "test-judge",
                tj_pkg.to_str().unwrap_or(""),
                tj_sub.to_str().unwrap_or(""),
                "--json",
            ])
            .stdin(Stdio::null())
            .output(),
        "run test-judge with Stdio::null()",
    );
    assert!(
        tj_out.status.success(),
        "test-judge with /dev/null stdin failed: {}",
        String::from_utf8_lossy(&tj_out.stderr)
    );
    let tj_val: Value = must(serde_json::from_slice(&tj_out.stdout), "parse tj_out");
    assert_eq!(tj_val["valid"], true);
    assert_eq!(tj_val["status"], "valid");
    assert_eq!(tj_val["measure"], 7.0);
    assert_eq!(tj_val["feedback"], "id=1");
    let _ = std::fs::remove_dir_all(&tj_dir);
}

#[test]
fn streaming_large_journal_rate_limit_modify_rollback_stalled_referee_stop_nondir_replace_and_unlogged_result()
 {
    let spam_h = Harness::new(&[r#"
if [ -f "$ROOT/after_nondir_replace" ]; then
    echo 4 > answer
    submit answer > /dev/null || exit 2
    until [ -f "$SMENOS_RUN/results/1/3.json" ]; do :; done
    printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
    exit 1
fi
i=1
while [ "$i" -le 40 ]; do
    printf 'not-json-line-%s\n' "$i" >> "$session/journal.jsonl"
    i=$((i + 1))
done
echo 10 > answer
submit answer > /dev/null || exit 2
until [ -f "$SMENOS_RUN/results/1/1.json" ]; do :; done
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#]);

    let spam_out = finished(spam_h.spawn());
    assert!(spam_out.status.success());
    let rej_events = spam_h.events_named("agent_journal_rejected");
    assert_eq!(
        rej_events.len(),
        9,
        "expected 8 rejected line events + 1 suppression notice, got {}",
        rej_events.len()
    );
    assert!(
        rej_events[8]["error"]
            .as_str()
            .unwrap_or("")
            .contains("suppressed")
    );

    must(
        std::fs::create_dir_all(spam_h.run.join("results/1/2")),
        "mkdir results/1/2",
    );
    must(
        std::fs::write(spam_h.run.join("results/1/2/answer"), "6\n"),
        "write results/1/2/answer",
    );
    must(
        std::fs::write(
            spam_h.run.join("results/1/2.json"),
            json!({
                "number": 2,
                "agent": 1,
                "leg": 1,
                "leg_number": 2,
                "at": 2005,
                "files": ["answer"],
                "verdict": "valid",
                "measure": 6.0,
                "feedback": "crashed before EVENT_RESULT",
                "withdraws": [1]
            })
            .to_string(),
        ),
        "write unlogged 2.json with withdraws",
    );
    {
        let mut jf = must(
            std::fs::OpenOptions::new()
                .append(true)
                .open(spam_h.run.join("journal.jsonl")),
            "open journal for >64MiB streaming test",
        );
        let sub_ev = format!(
            "{}\n",
            json!({"event": "submission", "at": 2003, "number": 2, "agent": 1, "leg": 1, "leg_number": 2}),
        );
        must(jf.write_all(sub_ev.as_bytes()), "write sub 2");
        let big_pad = "p".repeat(1_048_576);
        let filler_line = format!(
            "{}\n",
            json!({"event": "agent_journal_rejected", "at": 2004, "agent": 1, "error": big_pad})
        );
        for _ in 0..66 {
            must(jf.write_all(filler_line.as_bytes()), "append 1 MiB event");
        }
        must(jf.flush(), "flush >64MiB journal");
    }
    let journal_len = must(
        std::fs::metadata(spam_h.run.join("journal.jsonl")),
        "stat >64MiB journal",
    )
    .len();
    assert!(journal_len > 65 * 1024 * 1024, "journal_len={journal_len}");

    let big_status = spam_h.status_json_on(&spam_h.run);
    assert_eq!(big_status["submissions"]["valid"], 1);
    assert_eq!(big_status["submissions"]["withdrawn"], 1);

    must(
        std::fs::remove_dir_all(spam_h.run.join("agents/1")),
        "rm -rf agents/1",
    );
    must(
        std::fs::write(spam_h.run.join("agents/1"), "not-a-directory\n"),
        "replace agents/1 with regular file",
    );
    let rep_file = must(
        spam_h.command("replace").arg("1").output(),
        "offline replace when agents/1 is a regular file",
    );
    assert!(
        rep_file.status.success(),
        "offline replace on non-dir agents/1 failed: {}",
        String::from_utf8_lossy(&rep_file.stderr)
    );
    assert!(!spam_h.run.join("agents/1").exists());

    must(
        symlink("/dev/zero", spam_h.run.join("agents/1")),
        "replace agents/1 with symlink",
    );
    must(
        std::fs::write(spam_h.root.join("after_nondir_replace"), "1\n"),
        "enable part 2",
    );
    let cont_big = finished(spam_h.spawn_subcommand("continue"));
    assert!(
        cont_big.status.success(),
        "continue on >64MiB journal failed: {}",
        String::from_utf8_lossy(&cont_big.stderr)
    );
    assert_eq!(spam_h.result_json("1", 1)["withdrawn_by"], 2);
    assert_eq!(spam_h.result_json("1", 3)["verdict"], "valid");
    assert_eq!(spam_h.result_json("1", 3)["measure"], 4.0);

    let mod_h = Harness::new(&[r#"
rm -f "$session/task.md"
mkdir -p "$session/task.md"
printf 'ready\n' > "$ROOT/task_is_dir"
idle
"#]);
    let mod_child = mod_h.spawn();
    wait_for("agent replaced task.md with directory", || {
        mod_h.root.join("task_is_dir").exists()
    });
    let bad_mod = must(
        mod_h
            .command("modify")
            .args(["1", "--model", "expensive-model", "--prices", "99,99,99"])
            .output(),
        "modify when task.md is a directory",
    );
    assert_eq!(bad_mod.status.code(), Some(1));
    let session_cfg: Value = must(
        serde_json::from_str(&read_text(&mod_h.run.join("agents/1/config.json"))),
        "read agents/1/config.json",
    );
    assert_eq!(
        session_cfg["model"], "model-under-test",
        "rejected modify must not leave new model in agents/1/config.json: {session_cfg}"
    );
    let _ = must(mod_h.command("stop").output(), "stop mod_h");
    let _ = finished(mod_child);

    let listener = must(TcpListener::bind("127.0.0.1:0"), "bind stalled referee");
    let port = must(listener.local_addr(), "addr").port();
    let held_streams = Arc::new(Mutex::new(Vec::new()));
    let held_clone = Arc::clone(&held_streams);
    let ref_connected = Arc::new(Mutex::new(false));
    let ref_conn_clone = Arc::clone(&ref_connected);
    std::thread::spawn(move || {
        if let Some(Ok(stream)) = listener.incoming().next() {
            let _ = read_http_json_body(&stream);
            *must(ref_conn_clone.lock(), "lock connected") = true;
            must(held_clone.lock(), "lock held").push(stream);
        }
    });

    let stall_h = Harness::new(&[r#"
i=1
while [ "$i" -le 8 ]; do
    printf '{"event":"tool","command":"true","at":1000}\n' >> "$session/journal.jsonl"
    i=$((i + 1))
done
idle
"#])
    .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
    .with("leg_dollars", json!(10.0))
    .with(
        "referee",
        json!({ "kind": "plateau", "check_every_turns": 8 }),
    );
    let stall_child = stall_h.spawn();
    wait_for("stalled referee request connected", || {
        *must(ref_connected.lock(), "lock connected")
    });
    let stop_started = Instant::now();
    let s1_out = must(stall_h.command("stop").output(), "1st stop on stalled ref");
    assert!(s1_out.status.success());
    let _ = stall_h.command("stop").output();
    let stall_out = finished(stall_child);
    assert!(
        stop_started.elapsed() < Duration::from_secs(5),
        "stop hung on stalled referee HTTP call: {:?}",
        stop_started.elapsed()
    );
    assert!(stall_out.status.success());
    let ref_evs = stall_h.events_named("referee_check");
    assert_eq!(ref_evs.len(), 1);
    assert_eq!(ref_evs[0]["verdict"], "cancelled");
    assert_eq!(ref_evs[0]["cancelled"], true);
    assert_eq!(ref_evs[0]["referee_spend_dollars"], 0.0);
    drop(held_streams);
}

#[test]
fn name_schema_null_slots_and_status_json_timing_keys() {
    let harness = Harness::new(&[
        r#"
printf '1\n' > "$ROOT/a1_ready"
read _ < "$ROOT/a1_submit.fifo"
echo 12 > answer
submit answer > /dev/null || exit 2
idle
"#,
        r#"
printf '1\n' > "$ROOT/a2_ready"
idle
"#,
    ])
    .with("sandbox", json!("none"))
    .with("agents", json!([{ "name": "scout" }, {}]));
    let a1_submit = harness.root.join("a1_submit.fifo");
    mkfifo(&a1_submit);
    let child = harness.spawn();
    wait_for("both slots ready", || {
        harness.root.join("a1_ready").exists() && harness.root.join("a2_ready").exists()
    });
    let starts = harness.events_named("start");
    assert_eq!(starts[0]["names"], json!(["scout", null]));
    assert!(starts[0].get("roles").is_none());

    let pre_move = harness.status_json_on(&harness.run);
    assert!(pre_move.get("elapsed_seconds").is_none());
    assert!(pre_move["part_elapsed_seconds"].is_u64());
    assert!(pre_move["last_move_seconds"].is_null());
    assert!(pre_move["agents"][0].get("role").is_none());
    assert_eq!(pre_move["agents"][0]["name"], json!("scout"));
    assert_eq!(pre_move["agents"][1]["name"], Value::Null);

    let mod_unnamed = must(
        harness
            .command("modify")
            .args(["2", "--message", "stay unnamed"])
            .output(),
        "modify unnamed slot 2",
    );
    assert!(mod_unnamed.status.success());
    let rep_unnamed = must(
        harness
            .command("replace")
            .args(["2", "--message", "fresh unnamed"])
            .output(),
        "replace unnamed slot 2",
    );
    assert!(rep_unnamed.status.success());
    assert_eq!(
        harness.events_named("agent_modified")[0]["name"],
        Value::Null
    );
    assert!(
        harness.events_named("agent_modified")[0]
            .get("role")
            .is_none()
    );
    assert_eq!(
        harness.events_named("agent_replaced")[0]["name"],
        Value::Null
    );
    assert!(
        harness.events_named("agent_replaced")[0]
            .get("role")
            .is_none()
    );

    let join = release_fifo_async(&a1_submit);
    wait_for("record move settled", || {
        !harness.events_named("record").is_empty()
    });
    let _ = join.join();
    let post_move = harness.status_json_on(&harness.run);
    assert!(post_move.get("elapsed_seconds").is_none());
    assert!(post_move["last_move_seconds"].is_u64());
    let _ = must(harness.command("stop").output(), "stop harness");
    let _ = finished(child);
}
