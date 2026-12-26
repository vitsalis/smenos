use super::*;
use std::ffi::OsStr;
use std::io::Write;
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, atomic::AtomicBool};

#[track_caller]
fn stop_and_finish(swarm: &Swarm, child: Child) {
    let stop_out = swarm.command("stop").output().expect("stop swarm");
    assert!(
        stop_out.status.success(),
        "stop failed: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let out = finished(child);
    assert!(
        out.status.success(),
        "supervisor teardown failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[track_caller]
fn wait_while_alive(description: &str, child: &mut Child, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + STATE_WAIT;
    while !cond() {
        if let Some(st) = child.try_wait().expect("poll child") {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            if let Some(mut pipe) = child.stdout.take() {
                let _ = pipe.read_to_end(&mut stdout);
            }
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_end(&mut stderr);
            }
            panic!(
                "child exited early ({st}) waiting for {description}: stdout={} stderr={}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("timed out waiting for {description}");
        }
        pause_poll();
    }
}

#[test]
fn per_agent_session_fault_isolation_recreates_missing_dirs_and_contains_tampering() {
    let recover = Swarm::new_inotify(
        &[r#"
count_file="$session/home/starts"
n=0
if [ -f "$count_file" ]; then n=$(cat "$count_file"); fi
n=$((n + 1))
echo "$n" > "$count_file"
if [ "$n" -eq 1 ]; then
    rm -rf "$session/inbox" "$session/work"
    exit 0
fi
echo 17 > answer
submit answer > sub_id || exit 2
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#],
        false,
    );
    let out = finished(recover.spawn());
    assert!(
        out.status.success(),
        "recoverable missing dirs failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(recover.result("1", 1)["verdict"], "valid");
    assert_eq!(recover.result("1", 1)["measure"], 17.0);
}

#[test]
fn control_poll_single_accept_preserves_second_stop_and_rejects_queued_modify_and_third_stop() {
    let judge_cmd = r#"n=$(cat answer)
if [ "$n" -eq 10 ]; then
    printf 'started\n' > "$PACKAGE/../judge1_started"
    read _ < "$PACKAGE/../judge1_gate.fifo"
fi
echo "{\"status\":\"valid\",\"score\":$n,\"feedback\":\"ok\"}"
"#;
    let harness = Swarm::new_inotify(
        &[r#"
echo 10 > answer; submit answer > s1 || exit 2
until [ -f "$ROOT/judge1_started" ]; do :; done
echo 20 > answer; submit answer > s2 || exit 2
printf 'queued\n' > "$ROOT/all_queued"
idle
"#],
        false,
    )
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "sandbox": "none",
            "concurrency": 1,
            "command": judge_cmd,
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
        "referee": "relay",
    }));

    let judge1_gate = harness.root.join("judge1_gate.fifo");
    mkfifo(&judge1_gate);

    let child = harness.spawn();
    wait_for("sub 1 in judge and sub 2 queued", || {
        harness.root.join("judge1_started").exists()
            && harness.root.join("all_queued").exists()
            && harness.events_named("submission").len() == 2
    });

    let sock_path = harness.run.join("control.sock");
    let mut s1 = with_short_socket_path(&sock_path, |p| {
        UnixStream::connect(p).expect("connect stop 1")
    });
    let mut s2 = with_short_socket_path(&sock_path, |p| {
        UnixStream::connect(p).expect("connect stop 2")
    });
    s1.write_all(b"{\"command\":\"stop\"}\n")
        .expect("write stop 1");
    s2.write_all(b"{\"command\":\"stop\"}\n")
        .expect("write stop 2");

    let mut r1 = String::new();
    let mut r2 = String::new();
    s1.read_to_string(&mut r1).expect("read stop 1 reply");
    s2.read_to_string(&mut r2).expect("read stop 2 reply");
    let v1: Value = serde_json::from_str(r1.trim()).expect("parse stop 1");
    let v2: Value = serde_json::from_str(r2.trim()).expect("parse stop 2");
    assert_eq!(v1["status"], "stopped");
    assert_eq!(v2["status"], "stopped");

    let third_stop = harness.command("stop").output().expect("run 3rd stop");
    assert_eq!(third_stop.status.code(), Some(1));
    let third_err = String::from_utf8_lossy(&third_stop.stderr);
    assert!(
        third_err.contains("already stopping") && third_err.contains("in-flight judges finish"),
        "expected clear 3rd stop message, got: {third_err}"
    );

    let join = release_fifo_async(&judge1_gate);
    let out = finished(child);
    let _ = join.join();
    assert!(
        out.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        harness
            .events_named("end")
            .last()
            .and_then(|e| e["reason"].as_str()),
        Some("interrupted")
    );
    assert!(harness.run.join("results/1/1.json").exists());
    assert!(
        !harness.run.join("results/1/2.json").exists(),
        "2nd back-to-back stop must pause queued judge dispatches"
    );

    let drain_out = finished(harness.start_existing("drain"));
    assert!(
        drain_out.status.success(),
        "drain failed: {}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    assert!(harness.run.join("results/1/2.json").exists());
    let starts = harness.events_named("start");
    assert!(
        starts[1].get("ends_at").is_none(),
        "drain start event must omit ends_at: {}",
        starts[1]
    );
    let post_drain_status = harness.status();
    assert!(
        !post_drain_status.contains("/ 0.0 min"),
        "drain status must not print / 0.0 min: {post_drain_status}"
    );
    let post_drain_json = harness.status_json();
    assert!(post_drain_json["part_limit_seconds"].is_null());

    let q_harness = Swarm::new_inotify(
        &[r#"
printf 'ready\n' > "$ROOT/q_ready"
idle
"#],
        false,
    );
    let q_child = q_harness.spawn();
    wait_for("q_harness agent ready", || {
        q_harness.root.join("q_ready").exists()
    });
    let q_sock = q_harness.run.join("control.sock");
    let mut c_stop =
        with_short_socket_path(&q_sock, |p| UnixStream::connect(p).expect("connect stop"));
    let mut c_mod =
        with_short_socket_path(&q_sock, |p| UnixStream::connect(p).expect("connect modify"));
    c_stop
        .write_all(b"{\"command\":\"stop\"}\n")
        .expect("write stop");
    c_mod
        .write_all(
            b"{\"command\":\"modify\",\"agent\":1,\"name\":\"hijacked\",\"model\":\"hijacked-model\"}\n",
        )
        .expect("write queued modify");
    let mut stop_rep = String::new();
    let mut mod_rep = String::new();
    c_stop.read_to_string(&mut stop_rep).expect("read stop");
    c_mod.read_to_string(&mut mod_rep).expect("read modify");
    let stop_val: Value = serde_json::from_str(stop_rep.trim()).expect("parse stop");
    let mod_val: Value = serde_json::from_str(mod_rep.trim()).expect("parse modify");
    assert_eq!(stop_val["status"], "stopped");
    assert_eq!(mod_val["status"], "error");
    assert!(
        mod_val["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("already ending")),
        "expected already ending error on queued modify, got: {mod_val}"
    );
    let q_out = finished(q_child);
    assert!(
        q_out.status.success(),
        "q_harness stop failed: {}",
        String::from_utf8_lossy(&q_out.stderr)
    );
    let persisted_cfg = read_json(&q_harness.run.join("config.json"));
    assert_eq!(persisted_cfg["agents"], json!(1));
}

#[test]
fn offline_and_live_replace_quiesce_tracking_symlink_paths_and_modify_wakes_referee_wait() {
    let harness = Swarm::new_inotify(
        &[
            r#"
if [ ! -f "$ROOT/part2_mode" ]; then
    printf '{"turn":1,"at":1000,"afresh":true,"input":[],"output":[],"usage":{"input_tokens":10,"cached_input_tokens":0,"output_tokens":5}}\n'
    echo "slot1 boom" >&2
    exit 1
fi
echo 11 > answer
submit answer > /dev/null || exit 2
until [ -f "$SMENOS_RUN/results/1/1.json" ]; do :; done
printf '1\n' > "$ROOT/p2_a1_done"
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#,
            r#"
until [ -f "$ROOT/p2_a1_done" ]; do :; done
echo 7 > answer
submit answer > /dev/null || exit 2
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#,
        ],
        false,
    )
    .with("agents", json!(1))
    .with("package", json!("../package"));

    let nested_dir = harness.root.join("links/deep");
    std::fs::create_dir_all(&nested_dir).expect("mkdir nested links");
    let sym_run = nested_dir.join("sym-run");
    symlink(&harness.run, &sym_run).expect("create run symlink");

    let part1_out = finished(harness.spawn());
    assert_eq!(part1_out.status.code(), Some(1));

    let trace_len = std::fs::metadata(harness.run.join("traces/1.jsonl"))
        .expect("stat traces/1.jsonl")
        .len();
    assert!(trace_len > 0);

    let pre_replace_json = harness.status_json_on(&sym_run);
    assert_eq!(pre_replace_json["agents"][0]["restarts"], 3);
    assert_eq!(pre_replace_json["agents"][0]["output"], "slot1 boom");

    let rep_out = harness
        .command_on("replace", &sym_run)
        .arg("1")
        .output()
        .expect("offline replace via symlink");
    assert!(
        rep_out.status.success(),
        "offline replace failed: {}",
        String::from_utf8_lossy(&rep_out.stderr)
    );
    let replaced_ev = harness.events_named("agent_replaced");
    assert_eq!(replaced_ev.len(), 1);
    assert_eq!(replaced_ev[0]["trace_offset"], trace_len);

    let post_replace_json = harness.status_json_on(&sym_run);
    assert_eq!(post_replace_json["agents"][0]["leg"], 2);

    std::fs::write(harness.root.join("part2_mode"), "1\n").expect("enable part2_mode");
    write_bytes(&harness.run.join("agents/2/work/stale"), b"bad\n");
    let mut grown_cfg = harness.config.clone();
    grown_cfg["agents"] = json!(2);
    harness.write_config(&grown_cfg);
    let cont_out = harness
        .command_on("continue", &sym_run)
        .stdin(Stdio::null())
        .output()
        .expect("continue grown run via symlink");
    assert!(
        cont_out.status.success(),
        "continue failed: {}",
        String::from_utf8_lossy(&cont_out.stderr)
    );
    assert!(!harness.run.join("agents/2/work/stale").exists());
    assert_eq!(harness.result("1", 1)["verdict"], "valid");
    assert_eq!(harness.result("2", 2)["verdict"], "valid");
    let post_cont_json = harness.status_json_on(&sym_run);
    assert_eq!(post_cont_json["agents"][0]["restarts"], 0);

    let q_swarm = Swarm::new_inotify(
        &[
            r#"
if [ ! -f "$ROOT/a1_replaced" ]; then
    if [ ! -f "$ROOT/a1_failed_once" ]; then
        printf '1\n' > "$ROOT/a1_failed_once"
        echo "slot1 transient crash" >&2
        exit 1
    fi
    echo "acct-a quota hit" >&2
    exit 3
fi
printf 'a1_running_on_c\n' > "$ROOT/a1_on_c"
idle
"#,
            "idle",
            "idle",
        ],
        false,
    );
    q_swarm.add_api_key_account("acct-a", "openai-responses", "sk-a");
    q_swarm.add_api_key_account("acct-b", "openai-responses", "sk-b");
    q_swarm.add_api_key_account("acct-c", "openai-responses", "sk-c");
    let q_swarm = q_swarm.with(
        "agents",
        json!([
            { "name": "s1", "account": "acct-a", "model": "m1" },
            { "name": "s2", "account": "acct-a", "model": "m1" },
            { "name": "s3", "account": "acct-b", "model": "m1" },
        ]),
    );
    let q_child = q_swarm.spawn();
    wait_for("slots 1 & 2 quiesced on acct-a", || {
        q_swarm.events_named("agent_quiesced").len() == 2
    });
    let q_events = q_swarm.events_named("agent_quiesced");
    assert_eq!(q_events[0]["output_last_line"], "acct-a quota hit");

    std::fs::write(q_swarm.root.join("a1_replaced"), "1\n").expect("mark a1_replaced");
    let rep1 = q_swarm
        .command("replace")
        .args(["1", "--account", "acct-c"])
        .output()
        .expect("replace slot 1 onto acct-c");
    assert!(
        rep1.status.success(),
        "{}",
        String::from_utf8_lossy(&rep1.stderr)
    );
    wait_for("slot 1 running on acct-c", || {
        q_swarm.root.join("a1_on_c").exists()
    });
    let mid_status = q_swarm.status_json();
    assert_eq!(mid_status["agents"][0]["state"], "running");
    assert_eq!(mid_status["agents"][0]["restarts"], 0);
    assert!(mid_status["agents"][0]["output"].is_null());
    assert_eq!(mid_status["agents"][1]["state"], "quiesced (usage_limit)");

    let rep2 = q_swarm
        .command("replace")
        .args(["2", "--name", "s2-still-a"])
        .output()
        .expect("replace slot 2 keeping quiesced acct-a");
    assert!(
        rep2.status.success(),
        "{}",
        String::from_utf8_lossy(&rep2.stderr)
    );
    let after_rep2 = q_swarm.status_json();
    assert_eq!(
        after_rep2["agents"][1]["state"], "quiesced (usage_limit)",
        "slot 2 on still-quiesced acct-a must remain quiesced: {after_rep2}"
    );
    stop_and_finish(&q_swarm, q_child);

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock referee");
    let port = listener.local_addr().expect("local_addr").port();
    let mod_harness = Swarm::new_inotify(
        &[r#"
count_file="$session/home/turn_count"
n=0
if [ -f "$count_file" ]; then n=$(cat "$count_file"); fi
n=$((n + 1))
echo "$n" > "$count_file"
if [ "$n" -eq 1 ]; then
    echo keep_me > marker.txt
    i=1
    while [ "$i" -le 8 ]; do
        printf '{"event":"tool","command":"true","at":1000}\n' >> "$session/journal.jsonl"
        i=$((i + 1))
    done
    exit 0
fi
cat "$session"/inbox/*-modified.md > got_message.txt
printf 'woke_up\n' > "$ROOT/woke_up"
idle
"#],
        false,
    )
    .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
    .with(
        "prices",
        json!({ "input": 2.0, "cached_input": 0.5, "output": 10.0 }),
    )
    .with("leg_dollars", json!(10.0))
    .with(
        "referee",
        json!({ "kind": "plateau", "check_every_turns": 8 }),
    )
    .with_continue_wait(Some(120));
    let brief_path = mod_harness.brief("focus.md", b"Initial focus brief.\n");
    let mod_harness = mod_harness.with(
        "agents",
        json!([{ "name": "explorer", "brief": "../focus.md" }]),
    );

    let ref_arrived = Arc::new(AtomicBool::new(false));
    let ref_arrived_clone = Arc::clone(&ref_arrived);
    let ref_gate = mod_harness.root.join("ref_http_gate.fifo");
    mkfifo(&ref_gate);
    let ref_gate_thread = ref_gate.clone();
    std::thread::spawn(move || {
        if let Some(Ok(mut stream)) = listener.incoming().next() {
            let _ = read_http_json_body(&stream);
            ref_arrived_clone.store(true, Ordering::SeqCst);
            let mut fifo = std::fs::File::open(&ref_gate_thread).expect("open ref_http_gate.fifo");
            let mut buf = [0_u8; 8];
            let _ = fifo.read(&mut buf);
            write_openai_sse_response(
                &mut stream,
                r#"{"decision":"RESET","plateau_score":95,"diagnosis":"stale reset"}"#,
                100_000,
                10_000,
            );
        }
    });

    let mod_child = mod_harness.spawn();
    wait_for(
        "plateau referee request in flight while WaitingContinue",
        || {
            ref_arrived.load(Ordering::SeqCst)
                && mod_harness
                    .events_named("agent_exit")
                    .iter()
                    .any(|e| e["then"] == "continue")
        },
    );

    std::fs::write(&brief_path, "Updated focus brief.\n").expect("update brief");
    let wake_started = Instant::now();
    let mod_out = mod_harness
        .command("modify")
        .args([
            "1",
            "--brief",
            brief_path.to_str().unwrap_or(""),
            "--message",
            "pivot strategy now",
        ])
        .output()
        .expect("run modify without --restart");
    assert!(
        mod_out.status.success(),
        "modify failed: {}",
        String::from_utf8_lossy(&mod_out.stderr)
    );

    wait_for(
        "agent woke from WaitingContinue before referee HTTP finished",
        || mod_harness.root.join("woke_up").exists(),
    );
    assert!(
        wake_started.elapsed() < Duration::from_secs(15),
        "modify must wake WaitingContinue immediately instead of waiting 120s: {:?}",
        wake_started.elapsed()
    );
    assert!(read(&mod_harness.work(1, "got_message.txt")).contains("pivot strategy now"));
    assert!(mod_harness.work(1, "marker.txt").exists());
    let cfg_on_disk = read_json(&mod_harness.run.join("config.json"));
    assert_eq!(cfg_on_disk["agents"][0]["brief"], "../focus.md");

    let join_ref = release_fifo_async(&ref_gate);
    let _ = join_ref.join();
    wait_for("cancelled referee tokens drained and journaled", || {
        !mod_harness.events_named("referee_check").is_empty()
    });
    assert!(
        mod_harness.events_named("leg_reset").is_empty(),
        "cancelled stale RESET must not wipe workspace after modify"
    );
    let ref_checks = mod_harness.events_named("referee_check");
    assert_eq!(ref_checks[0]["cancelled"], true);
    let billed = ref_checks[0]["referee_spend_dollars"]
        .as_f64()
        .unwrap_or(0.0);
    assert!((billed - 0.30).abs() < 1e-9, "expected $0.30, got {billed}");

    stop_and_finish(&mod_harness, mod_child);
}

#[test]
fn withdrawal_crash_recovery_and_concurrent_judge_usage_limit_spend_preservation() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind judge limit srv");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let parsed = read_http_json_body(&stream);
            if parsed.as_ref().and_then(|v| v["input"].as_str()) == Some("sub1-metered") {
                write_openai_sse_response(&mut stream, "ok", 25_000, 5_000);
            } else {
                let err_body = json!({"error": {"code": "subscription_sharing_usage_limit_exceeded", "message": "judge quota hit"}}).to_string();
                write_http_response(&mut stream, 402, "application/json", &err_body);
            }
        }
    });

    let spend_h = Swarm::new_inotify(
        &[
            r#"
echo 10 > answer; submit answer > /dev/null || exit 2
idle
"#,
            r#"
read _ < "$ROOT/go_a2.fifo"
echo 5 > answer; submit answer > /dev/null || exit 2
idle
"#,
        ],
        false,
    )
    .with(
        "judge_model",
        json!({
            "provider": "openai-responses",
            "model": "gpt-5-judge",
            "api_base": format!("http://{addr}"),
            "prices": { "input": 10.0, "cached_input": 1.0, "output": 20.0 }
        }),
    )
    .with("judge_budget_dollars", json!(10.0))
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "sandbox": "bwrap",
            "concurrency": 2,
            "command": "python3 \"$PACKAGE/judge/eval.py\"",
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": 134_217_728,
        },
        "referee": "relay",
    }));

    let eval_py = format!(
        r#"import json, os, pathlib, socket, sys
{PY_UNIX_RAW}
_inp = json.loads(sys.stdin.read())
val = int((pathlib.Path(os.environ["SMENOS_SUBMISSION"]) / "answer").read_text().strip())
tag = "sub1-metered" if val == 10 else "sub2-limit"
body = json.dumps({{"model": "gpt-5-judge", "stream": True, "input": tag}}).encode("utf-8")
req = (
    b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n"
    + f"Content-Length: {{len(body)}}\r\nConnection: close\r\n\r\n".encode("ascii")
    + body
)
raw = unix_raw_bytes(req, os.environ["SMENOS_PROXY_SOCKET"], 30.0)
head = raw.split(b"\r\n", 1)[0]
if b"402" in head:
    sys.stderr.write("judge quota hit\n")
    sys.exit(1)
assert b"200 OK" in head
if val == 10:
    r_fd, w_fd = os.pipe()
    os.read(r_fd, 1)
print(json.dumps({{"status": "valid", "score": val, "feedback": "metered"}}))
"#
    );
    write_bytes(&spend_h.package.join("judge/eval.py"), eval_py.as_bytes());
    let go_a2 = spend_h.root.join("go_a2.fifo");
    mkfifo(&go_a2);

    let sp_child = spend_h.spawn();
    wait_for("sub 1 metered while still in-flight", || {
        spend_h.run.join("journal.jsonl").exists()
            && spend_h.status_json()["judge_spend_dollars"]
                .as_f64()
                .unwrap_or(0.0)
                >= 0.35 - 1e-9
            && spend_h.events_named("result").is_empty()
    });
    let join_a2 = release_fifo_async(&go_a2);
    let sp_out = finished(sp_child);
    let _ = join_a2.join();
    assert!(
        sp_out.status.success(),
        "spend_h failed: {}",
        String::from_utf8_lossy(&sp_out.stderr)
    );
    assert_eq!(
        spend_h
            .events_named("end")
            .last()
            .and_then(|e| e["reason"].as_str()),
        Some("judge_usage_limit")
    );
    assert!(
        spend_h.events_named("result").is_empty(),
        "sub 1 must remain unsettled when killed by concurrent sub 2 judge_usage_limit: {:?}",
        spend_h.events_named("result")
    );
    let st_json = spend_h.status_json();
    let j_spend = st_json["judge_spend_dollars"].as_f64().unwrap_or(0.0);
    assert!(
        (j_spend - 0.35).abs() < 1e-9,
        "expected unsettled $0.35 (25k*$10 + 5k*$20) preserved on judge_usage_limit, got {j_spend}"
    );
    for id in ["1", "2"] {
        let r_out = spend_h
            .command("results")
            .args(["--id", id, "--json"])
            .output()
            .expect("results --id --json");
        assert!(r_out.status.success());
        let r_val: Value = serde_json::from_slice(&r_out.stdout).expect("parse result");
        assert_eq!(r_val["status"], "pending", "sub {id} must remain pending");
    }
}

#[test]
fn referee_malformed_and_fatal_billing_effort_clamping_stale_discard_and_waiting_cap_status() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind referee server");
    let port = listener.local_addr().expect("addr").port();
    let seen_efforts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let efforts_clone = Arc::clone(&seen_efforts);

    let harness = Swarm::new_inotify(
        &[r#"
emit_eight() {
    i=1
    while [ "$i" -le 8 ]; do
        printf '{"event":"tool","command":"true","at":1000}\n' >> "$session/journal.jsonl"
        i=$((i + 1))
    done
}
if [ ! -f "$ROOT/leg1_ran" ]; then
    printf '1\n' > "$ROOT/leg1_ran"
    emit_eight
    read _ < "$ROOT/after_malformed.fifo"
    emit_eight
    read _ < "$ROOT/submit_during_ref2.fifo"
    echo 15 > answer
    submit answer > /dev/null || exit 2
    read _ < "$ROOT/after_sub_settled.fifo"
    emit_eight
    idle
fi
if [ ! -f "$ROOT/leg2_once" ]; then
    printf '1\n' > "$ROOT/leg2_once"
    emit_eight
    idle
fi
idle
"#],
        false,
    )
    .with("reasoning_effort", json!("low"))
    .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
    .with(
        "prices",
        json!({ "input": 10.0, "cached_input": 1.0, "output": 20.0 }),
    )
    .with("leg_dollars", json!(25.0))
    .with(
        "referee",
        json!({ "kind": "plateau", "check_every_turns": 8 }),
    )
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "sandbox": "none",
            "command": r#"printf '1\n' > "$PACKAGE/../judge_holding"; read _ < "$PACKAGE/../judge_open.fifo"; n=$(cat answer); echo "{\"status\":\"valid\",\"score\":$n,\"feedback\":\"ok\"}""#,
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
        "referee": "relay",
    }));

    let req2_in_flight = harness.root.join("req2_arrived");
    let req2_release = harness.root.join("req2_release.fifo");
    mkfifo(&req2_release);
    let req2_arrived_t = req2_in_flight.clone();
    let req2_release_t = req2_release.clone();

    std::thread::spawn(move || {
        for (idx, stream_res) in listener.incoming().enumerate() {
            let Ok(mut stream) = stream_res else {
                break;
            };
            if let Some(parsed) = read_http_json_body(&stream)
                && let Some(eff) = parsed["reasoning"]["effort"].as_str()
            {
                efforts_clone
                    .lock()
                    .expect("lock efforts")
                    .push(eff.to_owned());
            }

            if idx == 0 {
                write_openai_sse_response(&mut stream, "not-json-at-all", 50_000, 5_000);
            } else if idx == 1 {
                let _ = std::fs::write(&req2_arrived_t, "1\n");
                if let Ok(mut f) = std::fs::File::open(&req2_release_t) {
                    let mut b = [0_u8; 8];
                    let _ = f.read(&mut b);
                }
                write_openai_sse_response(
                    &mut stream,
                    r#"{"decision":"RESET","plateau_score":92,"diagnosis":"stale while judging"}"#,
                    20_000,
                    10_000,
                );
            } else if idx == 2 {
                write_openai_sse_response(
                    &mut stream,
                    r#"{"decision":"RESET","plateau_score":92,"diagnosis":"plateaued"}"#,
                    20_000,
                    10_000,
                );
            } else {
                let err_body =
                    json!({"error": {"message": "model not found", "type": "not_found_error"}})
                        .to_string();
                write_http_response(&mut stream, 404, "application/json", &err_body);
                break;
            }
        }
    });

    let after_malformed = harness.root.join("after_malformed.fifo");
    let submit_during_ref2 = harness.root.join("submit_during_ref2.fifo");
    let judge_open = harness.root.join("judge_open.fifo");
    let after_sub_settled = harness.root.join("after_sub_settled.fifo");
    for f in [
        &after_malformed,
        &submit_during_ref2,
        &judge_open,
        &after_sub_settled,
    ] {
        mkfifo(f);
    }

    let mut child = harness.spawn();
    wait_for("first malformed referee check billed and journaled", || {
        harness.events_named("referee_check").len() == 1
    });
    let rc0 = &harness.events_named("referee_check")[0];
    assert_eq!(rc0["status"], "transient_error");
    assert!((rc0["referee_spend_dollars"].as_f64().unwrap_or(0.0) - 0.60).abs() < 1e-9);
    assert_eq!(
        seen_efforts.lock().expect("lock efforts").as_slice(),
        &["low".to_owned()]
    );

    let j_am = release_fifo_async(&after_malformed);
    wait_for("second referee call in flight", || req2_in_flight.exists());
    let j_sub = release_fifo_async(&submit_during_ref2);
    wait_for(
        "submission 1 holding in judge while referee 2 in flight",
        || harness.root.join("judge_holding").exists(),
    );
    let j_ref2 = release_fifo_async(&req2_release);
    wait_for(
        "referee 2 RESET discarded as stale while submission 1 unsettled",
        || harness.events_named("referee_check").len() == 2,
    );
    assert_eq!(
        harness.events_named("referee_check")[1]["stale_discarded"],
        true
    );
    assert!(
        harness.events_named("leg_reset").is_empty(),
        "stale RESET during unsettled submission must not reset leg"
    );

    let j_jopen = release_fifo_async(&judge_open);
    wait_for("submission 1 settled", || {
        harness.run.join("results/1/1.json").exists()
    });
    let j_after_sub = release_fifo_async(&after_sub_settled);
    wait_while_alive("leg_reset and 4th fatal referee_check", &mut child, || {
        harness.events_named("leg_reset").len() == 1
            && harness.events_named("referee_check").len() >= 4
    });
    assert_eq!(harness.events_named("leg_reset")[0]["reason"], "referee");
    let rc3 = &harness.events_named("referee_check")[3];
    assert_eq!(rc3["status"], "fatal_error");
    assert_eq!(rc3["referee_spend_dollars"], 0.0);

    let _ = j_am.join();
    let _ = j_sub.join();
    let _ = j_ref2.join();
    let _ = j_jopen.join();
    let _ = j_after_sub.join();
    stop_and_finish(&harness, child);

    let cap_h = Swarm::new_inotify(
        &[r#"
if [ ! -f "$ROOT/cap_leg1_done" ]; then
    printf '1\n' > "$ROOT/cap_leg1_done"
    echo 9 > answer
    submit answer > /dev/null || exit 2
    printf '{"event":"model","turn":1,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0,"seconds":0.1}\n' >> "$session/journal.jsonl"
fi
idle
"#],
        false,
    )
    .with(
        "prices",
        json!({ "input": 2.0, "cached_input": 0.0, "output": 2.0 }),
    )
    .with("leg_dollars", json!(1.0))
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "sandbox": "none",
            "command": r#"printf '1\n' > "$PACKAGE/../cap_judging"; read _ < "$PACKAGE/../cap_open.fifo"; echo '{"status":"valid","score":9,"feedback":"ok"}'"#,
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
        "referee": "relay",
    }));
    let cap_open = cap_h.root.join("cap_open.fifo");
    mkfifo(&cap_open);
    let cap_child = cap_h.spawn();
    wait_for("agent_waiting_cap emitted while judge holds sub 1", || {
        cap_h.root.join("cap_judging").exists()
            && !cap_h.events_named("agent_waiting_cap").is_empty()
    });
    let cap_status = cap_h.status_json();
    assert_eq!(
        cap_status["agents"][0]["state"],
        "waiting reset (leg_budget)"
    );
    assert!(cap_status["agents"][0]["idle_seconds"].is_null());
    let j_cap = release_fifo_async(&cap_open);
    wait_for("leg_reset after submission settled", || {
        !cap_h.events_named("leg_reset").is_empty()
    });
    let _ = j_cap.join();
    stop_and_finish(&cap_h, cap_child);
}

#[test]
fn scaffold_catalog_validation_init_checks_and_test_judge_parity() {
    let root = TempDir::new("scaffold-parity");
    let cfg_dir = root.join("cfg");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");

    let cli_cmd = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_smenos"));
        cmd.env("SMENOS_CONFIG_DIR", &cfg_dir);
        cmd
    };
    let run_cli = |args: &[&OsStr], label: &str| cli_cmd().args(args).output().expect(label);

    let cat_pkg = root.join("cat-pkg");
    let init_pkg_out = run_cli(
        &[
            OsStr::new("init-package"),
            cat_pkg.as_os_str(),
            OsStr::new("--objective"),
            OsStr::new("catalog"),
        ],
        "init-package catalog",
    );
    assert!(init_pkg_out.status.success());

    let no_rec_out = run_cli(
        &[OsStr::new("test-judge"), cat_pkg.as_os_str()],
        "test-judge missing baseline/",
    );
    assert_eq!(no_rec_out.status.code(), Some(1));
    let no_rec_err = String::from_utf8_lossy(&no_rec_out.stderr);
    assert!(
        no_rec_err.contains("baseline") && no_rec_err.contains("<submission-dir>"),
        "expected missing-baseline diagnostic: {no_rec_err}"
    );

    for (idx, (bad_payload, expected_feedback)) in [
        (
            json!({"key": "bug\u{0007}bell", "summary": "ok"}),
            "control characters",
        ),
        (
            json!({"key": "bug\u{007f}del", "summary": "ok"}),
            "control characters",
        ),
        (
            json!({"key": "bug\u{0085}nel", "summary": "ok"}),
            "control characters",
        ),
        (
            json!({"key": "auth/bypass", "summary": "nul\u{0000}byte"}),
            "NUL",
        ),
        (
            json!({"key": "unknown/key", "summary": "ok"}),
            "unknown key",
        ),
    ]
    .iter()
    .enumerate()
    {
        let sub_dir = root.join(format!("bad-cat-{idx}"));
        write_json(&sub_dir.join("finding.json"), bad_payload);
        let tj = run_cli(
            &[
                OsStr::new("test-judge"),
                cat_pkg.as_os_str(),
                sub_dir.as_os_str(),
                OsStr::new("--json"),
            ],
            "test-judge bad catalog payload",
        );
        assert_eq!(tj.status.code(), Some(1), "payload {idx} should fail");
        let parsed: Value = serde_json::from_slice(&tj.stdout).expect("parse tj json");
        assert_eq!(parsed["valid"], false);
        assert_eq!(parsed["status"], "invalid");
        assert!(
            parsed["feedback"]
                .as_str()
                .is_some_and(|fb| fb.contains(expected_feedback)),
            "payload {idx}: expected {expected_feedback:?} in feedback, got: {parsed}"
        );
    }

    let good_sub = root.join("good-cat");
    write_json(
        &good_sub.join("finding.json"),
        &json!({"key": "auth/bypass", "summary": "clean"}),
    );
    let good_tj = run_cli(
        &[
            OsStr::new("test-judge"),
            cat_pkg.as_os_str(),
            good_sub.as_os_str(),
            OsStr::new("--json"),
        ],
        "test-judge good catalog payload",
    );
    assert!(good_tj.status.success());
    let good_val: Value = serde_json::from_slice(&good_tj.stdout).expect("parse good tj");
    assert_eq!(good_val["valid"], true);
    assert_eq!(good_val["status"], "valid");
    assert_eq!(good_val["key"], "auth/bypass");

    let run_no_prices = root.join("run-no-prices");
    let no_prices_init = run_cli(
        &[
            OsStr::new("init"),
            run_no_prices.as_os_str(),
            OsStr::new("--package"),
            cat_pkg.as_os_str(),
            OsStr::new("--model"),
            OsStr::new("custom-gpt"),
        ],
        "init --model without --prices",
    );
    assert_eq!(no_prices_init.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&no_prices_init.stderr).contains("--prices"));

    let run_with_prices = root.join("run-with-prices");
    let with_prices_init = run_cli(
        &[
            OsStr::new("init"),
            run_with_prices.as_os_str(),
            OsStr::new("--package"),
            cat_pkg.as_os_str(),
            OsStr::new("--model"),
            OsStr::new("custom-gpt"),
            OsStr::new("--prices"),
            OsStr::new("2.0,0.2,8.0"),
        ],
        "init --model with --prices",
    );
    assert!(with_prices_init.status.success());
    let init_cfg = read_json(&run_with_prices.join("config.json"));
    assert_eq!(init_cfg["model"], "custom-gpt");
    assert_eq!(
        init_cfg["prices"],
        json!({"input": 2.0, "cached_input": 0.2, "output": 8.0})
    );

    let broken_pkg = root.join("broken-pkg");
    let run_broken = root.join("run-broken");
    write_bytes(&broken_pkg.join("brief.md"), b"Brief.\n");
    write_bytes(&broken_pkg.join("manifest.json"), b"{not-json");
    let broken_init = run_cli(
        &[
            OsStr::new("init"),
            run_broken.as_os_str(),
            OsStr::new("--package"),
            broken_pkg.as_os_str(),
        ],
        "init on broken package",
    );
    assert_eq!(broken_init.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&broken_init.stderr).contains("manifest.json"),
        "{}",
        String::from_utf8_lossy(&broken_init.stderr)
    );
    assert!(!run_broken.join("config.json").exists());

    let parity_pkg = root.join("parity-pkg");
    let parity_sub = root.join("parity-sub");
    write_bytes(&parity_pkg.join("brief.md"), b"Brief.\n");
    write_json(
        &parity_pkg.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "sandbox": "none",
                "command": "cat answer",
                "time_limit_seconds": 30,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            }
        }),
    );

    write_json(
        &parity_sub.join("answer"),
        &json!({"status": "valid", "score": 10.0, "withdraws": [0], "feedback": "cmd"}),
    );
    let w0_absent = run_cli(
        &[
            OsStr::new("test-judge"),
            parity_pkg.as_os_str(),
            parity_sub.as_os_str(),
            OsStr::new("--json"),
        ],
        "test-judge withdraw [0] without baseline/",
    );
    assert_eq!(w0_absent.status.code(), Some(1));
    let w0_absent_val: Value = serde_json::from_slice(&w0_absent.stdout).expect("parse w0_absent");
    assert_eq!(w0_absent_val["fault"], "invalid_withdrawal");

    write_json(
        &parity_pkg.join("baseline/answer"),
        &json!({"status": "valid", "score": 1.0, "feedback": "base"}),
    );
    let w0_present = run_cli(
        &[
            OsStr::new("test-judge"),
            parity_pkg.as_os_str(),
            parity_sub.as_os_str(),
            OsStr::new("--json"),
        ],
        "test-judge withdraw [0] with baseline/",
    );
    assert!(
        w0_present.status.success(),
        "{}",
        String::from_utf8_lossy(&w0_present.stderr)
    );
    let w0_present_val: Value =
        serde_json::from_slice(&w0_present.stdout).expect("parse w0_present");
    assert_eq!(w0_present_val["valid"], true);
    assert_eq!(w0_present_val["score"], 10.0);

    let sig_pkg = root.join("sig-pkg");
    let sig_fifo = root.join("sig_hold.fifo");
    mkfifo(&sig_fifo);
    write_bytes(&sig_pkg.join("brief.md"), b"Brief.\n");
    write_bytes(&sig_pkg.join("baseline/answer"), b"1\n");
    write_json(
        &sig_pkg.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "sandbox": "none",
                "command": format!(
                    "pwd > \"{}/judge_pwd\"; echo $$ > \"{}/judge_pid\"; exec 9<>\"{}\"; read _ <&9",
                    root.path().display(),
                    root.path().display(),
                    sig_fifo.display()
                ),
                "time_limit_seconds": 60,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            }
        }),
    );
    let mut tj_child = cli_cmd()
        .args([OsStr::new("test-judge"), sig_pkg.as_os_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn test-judge for SIGTERM");
    wait_while_alive(
        "test-judge wrote judge_pwd and judge_pid",
        &mut tj_child,
        || root.join("judge_pwd").exists() && root.join("judge_pid").exists(),
    );
    let work_pwd = PathBuf::from(read(&root.join("judge_pwd")).trim());
    let scratch_dir = work_pwd
        .ancestors()
        .nth(3)
        .expect("missing scratch ancestor")
        .to_path_buf();
    assert!(scratch_dir.exists());
    let judge_pid: u32 = read(&root.join("judge_pid"))
        .trim()
        .parse()
        .expect("parse judge_pid");
    signal_pid(tj_child.id(), "TERM");
    let _ = exited(&mut tj_child);
    wait_for(
        "scratch_dir removed and judge child killed after SIGTERM",
        || {
            let proc_gone = !Path::new(&format!("/proc/{judge_pid}")).exists();
            !scratch_dir.exists() && proc_gone
        },
    );

    let bad_base_pkg = root.join("bad-base-pkg");
    write_bytes(&bad_base_pkg.join("brief.md"), b"Brief.\n");
    write_json(
        &bad_base_pkg.join("baseline/answer"),
        &json!({"status": "invalid", "feedback": "bad seed"}),
    );
    write_json(
        &bad_base_pkg.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "sandbox": "none",
                "command": "cat answer",
                "time_limit_seconds": 30,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            }
        }),
    );
    let bad_rec_h = Swarm::new_inotify(&["exit 0"], false).with("package", json!(bad_base_pkg));
    bad_rec_h.config_write();
    let failed_start = bad_rec_h
        .command("run")
        .stdin(Stdio::null())
        .output()
        .expect("run with bad starting baseline");
    assert_eq!(failed_start.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&failed_start.stderr).contains("bad seed"),
        "{}",
        String::from_utf8_lossy(&failed_start.stderr)
    );
    assert!(
        !bad_rec_h.run.join("results/package/0").exists(),
        "failed starting baseline check must clean results/package/0"
    );
}
