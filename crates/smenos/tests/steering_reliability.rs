mod steering_reliability_support;

use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use steering_reliability_support::{
    DEFAULT_MEMORY_BYTES, Harness, JUDGE_TIME_LIMIT_SECONDS, exited, finished, mkfifo, must,
    next_temp_dir, read_http_json_body, read_text, release_fifo_async, send_signal, wait_for,
    write_http_json_error, write_openai_sse_response,
};

#[test]
fn per_agent_session_fault_isolation_recreates_missing_dirs_and_contains_tampering() {
    let recover = Harness::new(&[r#"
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
"#]);
    let out = finished(recover.spawn());
    assert!(
        out.status.success(),
        "recoverable missing dirs failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(recover.result_json("1", 1)["verdict"], "valid");
    assert_eq!(recover.result_json("1", 1)["measure"], 17.0);

    let sibling_gate = "slot2_release.fifo";
    let tamper = Harness::new(&[
        r#"
rm -f "$session/output"
ln -s /etc/passwd "$session/output"
rm -rf "$session/inbox"
ln -s /tmp "$session/inbox"
exit 1
"#,
        r#"
echo 5 > answer
submit answer > sub_id || exit 2
until ls "$session"/inbox/*-result-1.md >/dev/null 2>&1; do
    :
done
cp "$session"/inbox/*-result-1.md verdict.txt
read _ < "$ROOT/slot2_release.fifo"
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#,
    ])
    .with("sandbox", json!("none"));
    let fifo_path = tamper.root.join(sibling_gate);
    mkfifo(&fifo_path);

    let child = tamper.spawn();
    wait_for(
        "slot 1 ended from session_fault while slot 2 received verdict",
        || {
            let exits = tamper.events_named("agent_exit");
            let slot1_ended = exits
                .iter()
                .any(|ev| ev["agent"] == 1 && ev["then"] == "ended");
            slot1_ended && tamper.run.join("agents/2/work/verdict.txt").exists()
        },
    );

    let live_status = tamper.status_text_on(&tamper.run);
    assert!(
        live_status.contains("ended: session fault after 3 restarts"),
        "expected session fault state on slot 1: {live_status}"
    );
    assert!(
        live_status.contains("\n2\t-\tmodel-under-test\trunning\t"),
        "expected slot 2 still running undisturbed: {live_status}"
    );

    let join = release_fifo_async(&fifo_path);
    let out = finished(child);
    let _ = join.join();
    assert!(
        out.status.success(),
        "tamper isolation run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(tamper.result_json("2", 1)["verdict"], "valid");
    assert_eq!(tamper.result_json("2", 1)["measure"], 5.0);
    assert_eq!(read_text(&tamper.run.join("record/answer")), "5\n");
}

#[test]
fn control_poll_single_accept_preserves_second_stop_and_rejects_queued_modify_and_third_stop() {
    let judge_cmd = r#"n=$(cat answer)
if [ "$n" -eq 10 ]; then
    printf 'started\n' > "$PACKAGE/../judge1_started"
    read _ < "$PACKAGE/../judge1_gate.fifo"
fi
echo "{\"valid\":true,\"measure\":$n,\"notes\":\"ok\"}"
"#;
    let harness = Harness::new(&[r#"
echo 10 > answer; submit answer > s1 || exit 2
until [ -f "$ROOT/judge1_started" ]; do :; done
echo 20 > answer; submit answer > s2 || exit 2
printf 'queued\n' > "$ROOT/all_queued"
idle
"#])
    .with("sandbox", json!("none"))
    .with("judge_concurrency", json!(1))
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": DEFAULT_MEMORY_BYTES,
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
    let mut s1 = must(UnixStream::connect(&sock_path), "connect stop 1");
    let mut s2 = must(UnixStream::connect(&sock_path), "connect stop 2");
    must(s1.write_all(b"{\"command\":\"stop\"}\n"), "write stop 1");
    must(s2.write_all(b"{\"command\":\"stop\"}\n"), "write stop 2");

    let mut r1 = String::new();
    let mut r2 = String::new();
    must(s1.read_to_string(&mut r1), "read stop 1 reply");
    must(s2.read_to_string(&mut r2), "read stop 2 reply");
    let v1: Value = must(serde_json::from_str(r1.trim()), "parse stop 1");
    let v2: Value = must(serde_json::from_str(r2.trim()), "parse stop 2");
    assert_eq!(v1["status"], "stopped");
    assert_eq!(v2["status"], "stopped");

    let third_stop = must(harness.command("stop").output(), "run 3rd stop");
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

    let drain_out = finished(harness.spawn_subcommand("drain"));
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
    let post_drain_status = harness.status_text_on(&harness.run);
    assert!(
        !post_drain_status.contains("/ 0.0 min"),
        "drain status must not print / 0.0 min: {post_drain_status}"
    );
    let post_drain_json = harness.status_json_on(&harness.run);
    assert!(post_drain_json["part_limit_seconds"].is_null());

    let q_harness = Harness::new(&[r#"
printf 'ready\n' > "$ROOT/q_ready"
idle
"#])
    .with("sandbox", json!("none"));
    let q_child = q_harness.spawn();
    wait_for("q_harness agent ready", || {
        q_harness.root.join("q_ready").exists()
    });
    let q_sock = q_harness.run.join("control.sock");
    let mut c_stop = must(UnixStream::connect(&q_sock), "connect stop");
    let mut c_mod = must(UnixStream::connect(&q_sock), "connect modify");
    must(c_stop.write_all(b"{\"command\":\"stop\"}\n"), "write stop");
    must(
        c_mod.write_all(
            b"{\"command\":\"modify\",\"agent\":1,\"name\":\"hijacked\",\"model\":\"hijacked-model\"}\n",
        ),
        "write queued modify",
    );
    let mut stop_rep = String::new();
    let mut mod_rep = String::new();
    must(c_stop.read_to_string(&mut stop_rep), "read stop");
    must(c_mod.read_to_string(&mut mod_rep), "read modify");
    let stop_val: Value = must(serde_json::from_str(stop_rep.trim()), "parse stop");
    let mod_val: Value = must(serde_json::from_str(mod_rep.trim()), "parse modify");
    assert_eq!(stop_val["status"], "stopped");
    assert_eq!(mod_val["status"], "error");
    let _ = finished(q_child);
    let persisted_cfg: Value = must(
        serde_json::from_str(&read_text(&q_harness.run.join("config.json"))),
        "parse persisted config.json",
    );
    assert_eq!(persisted_cfg["model"], "model-under-test");
}

#[test]
fn offline_and_live_replace_quiesce_tracking_symlink_paths_and_modify_wakes_referee_wait() {
    let harness = Harness::new(&[
        r#"
if [ ! -f "$ROOT/part2_mode" ]; then
    printf '{"turn":1,"at":1000,"afresh":true,"input":[],"output":[],"usage":{"input_tokens":10,"cached_input_tokens":0,"output_tokens":5}}\n'
    echo "slot1 boom" >&2
    exit 1
fi
echo 11 > answer
submit answer > /dev/null || exit 2
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#,
        r#"
echo 7 > answer
submit answer > /dev/null || exit 2
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#,
    ])
    .with("agents", json!(1))
    .with("package", json!("../package"));

    let nested_dir = harness.root.join("links/deep");
    must(std::fs::create_dir_all(&nested_dir), "mkdir nested links");
    let sym_run = nested_dir.join("sym-run");
    must(symlink(&harness.run, &sym_run), "create run symlink");

    let part1_out = finished(harness.spawn());
    assert_eq!(part1_out.status.code(), Some(1));

    let trace_len = must(
        std::fs::metadata(harness.run.join("traces/1.jsonl")),
        "stat traces/1.jsonl",
    )
    .len();
    assert!(trace_len > 0);

    let pre_replace_json = harness.status_json_on(&sym_run);
    assert_eq!(pre_replace_json["agents"][0]["restarts"], 3);
    assert_eq!(pre_replace_json["agents"][0]["output"], "slot1 boom");

    let rep_out = must(
        harness.command_on("replace", &sym_run).arg("1").output(),
        "offline replace via symlink",
    );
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

    must(
        std::fs::write(harness.root.join("part2_mode"), "1\n"),
        "enable part2_mode",
    );
    must(
        std::fs::create_dir_all(harness.run.join("agents/2/work")),
        "create stray agents/2 dir before growth",
    );
    must(
        std::fs::write(harness.run.join("agents/2/work/stale"), "bad\n"),
        "seed stray file",
    );
    let mut grown_cfg = harness.config.clone();
    grown_cfg["agents"] = json!(2);
    must(
        std::fs::write(harness.run.join("config.json"), grown_cfg.to_string()),
        "write grown config",
    );
    let cont_out = must(
        harness
            .command_on("continue", &sym_run)
            .stdin(Stdio::null())
            .output(),
        "continue grown run via symlink",
    );
    assert!(
        cont_out.status.success(),
        "continue failed: {}",
        String::from_utf8_lossy(&cont_out.stderr)
    );
    assert!(!harness.run.join("agents/2/work/stale").exists());
    assert_eq!(harness.result_json("1", 1)["verdict"], "valid");
    assert_eq!(harness.result_json("2", 2)["verdict"], "valid");
    let post_cont_json = harness.status_json_on(&sym_run);
    assert_eq!(post_cont_json["agents"][0]["restarts"], 0);

    let q_swarm = Harness::new(&[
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
        r#"
printf 'a2_started\n' > "$ROOT/a2_started"
idle
"#,
        r#"
printf 'a3_started\n' > "$ROOT/a3_started"
idle
"#,
    ])
    .with("sandbox", json!("none"));
    q_swarm.add_account("acct-a", "openai-responses", "sk-a");
    q_swarm.add_account("acct-b", "openai-responses", "sk-b");
    q_swarm.add_account("acct-c", "openai-responses", "sk-c");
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

    must(
        std::fs::write(q_swarm.root.join("a1_replaced"), "1\n"),
        "mark a1_replaced",
    );
    let rep1 = must(
        q_swarm
            .command("replace")
            .args(["1", "--account", "acct-c"])
            .output(),
        "replace slot 1 onto acct-c",
    );
    assert!(
        rep1.status.success(),
        "{}",
        String::from_utf8_lossy(&rep1.stderr)
    );
    wait_for("slot 1 running on acct-c", || {
        q_swarm.root.join("a1_on_c").exists()
    });
    let mid_status = q_swarm.status_json_on(&q_swarm.run);
    assert_eq!(mid_status["agents"][0]["state"], "running");
    assert_eq!(mid_status["agents"][0]["restarts"], 0);
    assert!(mid_status["agents"][0]["output"].is_null());
    assert_eq!(mid_status["agents"][1]["state"], "quiesced (usage_limit)");

    let rep2 = must(
        q_swarm
            .command("replace")
            .args(["2", "--name", "s2-still-a"])
            .output(),
        "replace slot 2 keeping quiesced acct-a",
    );
    assert!(
        rep2.status.success(),
        "{}",
        String::from_utf8_lossy(&rep2.stderr)
    );
    let after_rep2 = q_swarm.status_json_on(&q_swarm.run);
    assert_eq!(
        after_rep2["agents"][1]["state"], "quiesced (usage_limit)",
        "slot 2 on still-quiesced acct-a must remain quiesced: {after_rep2}"
    );
    let _ = must(q_swarm.command("stop").output(), "stop q_swarm");
    let _ = finished(q_child);

    let listener = must(TcpListener::bind("127.0.0.1:0"), "bind mock referee");
    let port = must(listener.local_addr(), "local_addr").port();
    let ref_arrived = Arc::new(Mutex::new(false));
    let ref_arrived_clone = Arc::clone(&ref_arrived);
    let ref_gate = q_swarm.root.join("ref_http_gate.fifo");
    mkfifo(&ref_gate);
    let ref_gate_thread = ref_gate.clone();
    std::thread::spawn(move || {
        if let Some(Ok(mut stream)) = listener.incoming().next() {
            let _ = read_http_json_body(&stream);
            *must(ref_arrived_clone.lock(), "lock arrived") = true;
            let mut fifo = must(
                std::fs::File::open(&ref_gate_thread),
                "open ref_http_gate.fifo",
            );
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

    let mod_harness = Harness::new(&[r#"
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
"#])
    .with("sandbox", json!("none"))
    .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
    .with(
        "prices",
        json!({ "input": 2.0, "cached_input": 0.5, "output": 10.0 }),
    )
    .with(
        "relay",
        json!({ "leg_budget_dollars": 10.0, "referee_interval_seconds": 3600 }),
    );
    let brief_path = mod_harness.root.join("focus.md");
    must(
        std::fs::write(&brief_path, "Initial focus brief.\n"),
        "write brief",
    );
    let mod_harness = mod_harness.with(
        "agents",
        json!([{ "name": "explorer", "brief": "../focus.md" }]),
    );

    let mod_child = mod_harness.spawn();
    wait_for("ExitZero referee request in flight", || {
        *must(ref_arrived.lock(), "lock arrived")
    });

    must(
        std::fs::write(&brief_path, "Updated focus brief.\n"),
        "update brief",
    );
    let mod_out = must(
        mod_harness
            .command("modify")
            .args([
                "1",
                "--brief",
                brief_path.to_str().unwrap_or(""),
                "--message",
                "pivot strategy now",
            ])
            .output(),
        "run modify without --restart",
    );
    assert!(
        mod_out.status.success(),
        "modify failed: {}",
        String::from_utf8_lossy(&mod_out.stderr)
    );

    wait_for(
        "agent woke from WaitingRefereeContinue before referee HTTP finished",
        || mod_harness.root.join("woke_up").exists(),
    );
    assert!(
        read_text(&mod_harness.run.join("agents/1/work/got_message.txt"))
            .contains("pivot strategy now")
    );
    assert!(mod_harness.run.join("agents/1/work/marker.txt").exists());
    let cfg_on_disk: Value = must(
        serde_json::from_str(&read_text(&mod_harness.run.join("config.json"))),
        "read config.json",
    );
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

    let _ = must(mod_harness.command("stop").output(), "stop mod_harness");
    let _ = finished(mod_child);
}

#[test]
fn withdrawal_crash_recovery_commit_version_invalid_skip_isolated_withdraw_and_recheck_spend() {
    let crash_h = Harness::new(&[r#"
if [ ! -f "$ROOT/part2" ]; then
    echo 10 > answer
    submit answer > /dev/null || exit 2
    until [ -f "$SMENOS_RUN/results/1/1.json" ]; do :; done
    printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
    exit 1
fi
echo 'withdraw 4 [2]' > answer
submit answer > /dev/null || exit 2
until [ -f "$SMENOS_RUN/results/1/3.json" ]; do :; done
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#])
    .with("sandbox", json!("none"))
    .judge_json(json!({
        "sandbox": "none",
        "command": r#"line=$(cat answer); case "$line" in withdraw\ *) set -f; set -- $line; echo "{\"valid\":true,\"measure\":$2,\"notes\":\"ok\",\"withdraws\":$3}";; *) echo "{\"valid\":true,\"measure\":$line,\"notes\":\"ok\"}";; esac"#,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": DEFAULT_MEMORY_BYTES,
    }));
    let p1 = finished(crash_h.spawn());
    assert!(p1.status.success());
    assert_eq!(crash_h.result_json("1", 1)["verdict"], "valid");

    must(
        std::fs::create_dir_all(crash_h.run.join("results/1/2")),
        "mkdir results/1/2",
    );
    must(
        std::fs::write(crash_h.run.join("results/1/2/answer"), "8\n"),
        "write results/1/2/answer",
    );
    let mid_crash_2 = json!({
        "number": 2,
        "agent": 1,
        "leg": 1,
        "leg_number": 2,
        "at": 1005,
        "files": ["answer"],
        "verdict": "valid",
        "measure": 8.0,
        "notes": "mid-crash withdrawal",
        "withdraws": [1],
    });
    must(
        std::fs::write(
            crash_h.run.join("results/1/2.json"),
            mid_crash_2.to_string(),
        ),
        "write mid-crash 2.json while 1.json is still valid",
    );
    let mut journal_append = must(
        std::fs::OpenOptions::new()
            .append(true)
            .open(crash_h.run.join("journal.jsonl")),
        "open journal",
    );
    let sub2_line = format!(
        "{}\n",
        json!({"event": "submission", "at": 1004, "number": 2, "agent": 1, "leg": 1, "leg_number": 2})
    );
    must(
        journal_append.write_all(sub2_line.as_bytes()),
        "append sub 2 event",
    );

    let pre_cont_results = must(
        crash_h.command("results").arg("--json").output(),
        "results --json before continue",
    );
    assert!(
        pre_cont_results.status.success(),
        "{}",
        String::from_utf8_lossy(&pre_cont_results.stderr)
    );
    let res_arr: Value = must(
        serde_json::from_slice(&pre_cont_results.stdout),
        "parse results array",
    );
    assert_eq!(res_arr[0]["id"], 1);
    assert_eq!(res_arr[0]["verdict"], "withdrawn");
    assert_eq!(res_arr[0]["withdrawn_by"], 2);

    must(
        std::fs::write(crash_h.root.join("part2"), "1\n"),
        "enable part 2",
    );
    let p2 = finished(crash_h.spawn_subcommand("continue"));
    assert!(
        p2.status.success(),
        "continue after mid-withdrawal crash failed: {}",
        String::from_utf8_lossy(&p2.stderr)
    );
    assert_eq!(crash_h.result_json("1", 1)["verdict"], "withdrawn");
    assert_eq!(crash_h.result_json("1", 1)["withdrawn_by"], 2);
    assert_eq!(crash_h.result_json("1", 2)["verdict"], "withdrawn");
    assert_eq!(crash_h.result_json("1", 2)["withdrawn_by"], 3);
    assert!(crash_h.result_json("1", 2).get("withdraws").is_none());
    assert_eq!(crash_h.result_json("1", 3)["verdict"], "valid");

    let no_recheck_on_invalid = Harness::new(&[
        r#"
echo invalid_first > answer
submit answer > /dev/null || exit 2
until [ -f "$SMENOS_RUN/results/1/1.json" ]; do :; done
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#,
        r#"
read _ < "$ROOT/sub2_may_submit.fifo"
echo valid_second > answer
submit answer > /dev/null || exit 2
until [ -f "$SMENOS_RUN/results/2/2.json" ]; do :; done
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#,
    ])
    .with("sandbox", json!("none"))
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "sandbox": "none",
        "command": r#"v=$(cat answer)
if [ "$v" = "invalid_first" ]; then
    printf '1\n' > "$PACKAGE/../sub1_in_judge"
    read _ < "$PACKAGE/../sub1_release.fifo"
    echo '{"valid":false,"notes":"bad1"}'
else
    printf '1\n' > "$PACKAGE/../sub2_in_judge"
    read _ < "$PACKAGE/../sub2_release.fifo"
    echo '{"valid":true,"measure":12,"notes":"ok2"}'
fi"#,
        "recheck": {
            "command": r#"echo "$SMENOS_SUBMISSION" >> "$PACKAGE/../recheck_ran"; cat "$SMENOS_JUDGMENT""#,
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": DEFAULT_MEMORY_BYTES,
    }));
    let sub2_may_submit = no_recheck_on_invalid.root.join("sub2_may_submit.fifo");
    let sub1_release = no_recheck_on_invalid.root.join("sub1_release.fifo");
    let sub2_release = no_recheck_on_invalid.root.join("sub2_release.fifo");
    for f in [&sub2_may_submit, &sub1_release, &sub2_release] {
        mkfifo(f);
    }
    let nr_child = no_recheck_on_invalid.spawn();
    wait_for("sub 1 in judge", || {
        no_recheck_on_invalid.root.join("sub1_in_judge").exists()
    });
    let j_sub2 = release_fifo_async(&sub2_may_submit);
    wait_for("sub 2 also in judge at snapshot_version 0", || {
        no_recheck_on_invalid.root.join("sub2_in_judge").exists()
    });
    let j_r1 = release_fifo_async(&sub1_release);
    wait_for("sub 1 settled as invalid", || {
        no_recheck_on_invalid.run.join("results/1/1.json").exists()
    });
    let j_r2 = release_fifo_async(&sub2_release);
    let nr_out = finished(nr_child);
    let _ = j_sub2.join();
    let _ = j_r1.join();
    let _ = j_r2.join();
    assert!(nr_out.status.success());
    assert!(
        no_recheck_on_invalid.events_named("recheck").is_empty()
            && !no_recheck_on_invalid.root.join("recheck_ran").exists(),
        "Verdict::Invalid must NOT increment commit_version or trigger recheck"
    );

    let iso_h = Harness::new(&[
        r#"
echo 'plain 10' > answer; submit answer > /dev/null || exit 2
until [ -f "$SMENOS_RUN/results/1/1.json" ]; do :; done
echo 'withdraw 8 [1]' > answer; submit answer > /dev/null || exit 2
until [ -f "$SMENOS_RUN/results/1/2.json" ]; do :; done
printf 'done\n' > "$ROOT/a1_done"
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#,
        r#"
until [ -f "$ROOT/a1_done" ]; do :; done
echo 'withdraw 5 [0]' > answer; submit answer > /dev/null || exit 2
until [ -f "$SMENOS_RUN/results/2/3.json" ]; do :; done
echo 'withdraw 4 [2]' > answer; submit answer > /dev/null || exit 2
until [ -f "$SMENOS_RUN/results/2/4.json" ]; do :; done
printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
exit 1
"#,
    ])
    .with("sandbox", json!("none"))
    .with("isolated", json!(true))
    .judge_json(json!({
        "sandbox": "none",
        "command": r#"line=$(cat answer); set -f; set -- $line; if [ "$1" = "withdraw" ]; then echo "{\"valid\":true,\"measure\":$2,\"notes\":\"ok\",\"withdraws\":$3}"; else echo "{\"valid\":true,\"measure\":$2,\"notes\":\"ok\"}"; fi"#,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": DEFAULT_MEMORY_BYTES,
    }));
    must(
        std::fs::create_dir_all(iso_h.package.join("record")),
        "mkdir package record",
    );
    must(
        std::fs::write(iso_h.package.join("record/answer"), "plain 20\n"),
        "write package record",
    );
    let iso_out = finished(iso_h.spawn());
    assert!(iso_out.status.success());
    assert_eq!(iso_h.result_json("1", 1)["verdict"], "withdrawn");
    assert_eq!(iso_h.result_json("1", 2)["verdict"], "valid");
    assert_eq!(iso_h.result_json("2", 3)["verdict"], "invalid");
    assert_eq!(
        iso_h.result_json("2", 3)["failure_reason"],
        "invalid_withdrawal"
    );
    assert_eq!(iso_h.result_json("2", 4)["verdict"], "invalid");
    assert_eq!(
        iso_h.result_json("2", 4)["failure_reason"],
        "invalid_withdrawal"
    );
    assert_eq!(iso_h.result_json("package", 0)["verdict"], "valid");

    let spend_h = Harness::new(&[
        r#"
echo sub1 > answer; submit answer > /dev/null || exit 2
idle
"#,
        r#"
read _ < "$ROOT/s2_go.fifo"
echo sub2 > answer; submit answer > /dev/null || exit 2
idle
"#,
    ])
    .with("sandbox", json!("none"))
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "sandbox": "none",
        "command": r#"v=$(cat answer)
if [ "$v" = "sub1" ]; then
    printf '1\n' > "$PACKAGE/../s1_judging"
    read _ < "$PACKAGE/../s1_done.fifo"
    echo '{"valid":true,"measure":10,"notes":"s1","spend_dollars":0.10}'
else
    echo '{"valid":true,"measure":5,"notes":"s2","spend_dollars":0.25}'
fi"#,
        "recheck": {
            "command": r#"echo "recheck quota hit" >&2; exit 3"#,
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": DEFAULT_MEMORY_BYTES,
    }));
    let s2_go = spend_h.root.join("s2_go.fifo");
    let s1_done = spend_h.root.join("s1_done.fifo");
    mkfifo(&s2_go);
    mkfifo(&s1_done);
    let sp_child = spend_h.spawn();
    wait_for("sub 1 in judge", || {
        spend_h.root.join("s1_judging").exists()
    });
    let j_s2_go = release_fifo_async(&s2_go);
    wait_for(
        "sub 2 command stage finished and JudgeCommand journaled",
        || !spend_h.events_named("judge_command").is_empty(),
    );
    let j_s1_done = release_fifo_async(&s1_done);
    let sp_out = finished(sp_child);
    let _ = j_s2_go.join();
    let _ = j_s1_done.join();
    assert!(sp_out.status.success());
    assert_eq!(
        spend_h
            .events_named("end")
            .last()
            .and_then(|e| e["reason"].as_str()),
        Some("judge_usage_limit")
    );
    let st_json = spend_h.status_json_on(&spend_h.run);
    let j_spend = st_json["judge_spend_dollars"].as_f64().unwrap_or(0.0);
    assert!(
        (j_spend - 0.35).abs() < 1e-9,
        "expected $0.35 (0.10 + 0.25 command stage spend preserved), got {j_spend}"
    );
    let r2_out = must(
        spend_h
            .command("results")
            .args(["--id", "2", "--json"])
            .output(),
        "results --id 2 --json",
    );
    assert!(r2_out.status.success());
    let r2_val: Value = must(serde_json::from_slice(&r2_out.stdout), "parse r2");
    assert_eq!(r2_val["status"], "pending");
    assert!((r2_val["spend_dollars"].as_f64().unwrap_or(0.0) - 0.25).abs() < 1e-9);
}

#[test]
fn referee_malformed_and_fatal_billing_effort_clamping_pending_reset_and_waiting_cap_status() {
    let listener = must(TcpListener::bind("127.0.0.1:0"), "bind referee server");
    let port = must(listener.local_addr(), "addr").port();
    let seen_efforts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let efforts_clone = Arc::clone(&seen_efforts);

    let sync_dir = next_temp_dir("ref-sync");
    must(std::fs::create_dir_all(&sync_dir), "mkdir sync_dir");
    let req2_in_flight = sync_dir.join("req2_arrived");
    let req2_release = sync_dir.join("req2_release.fifo");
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
                must(efforts_clone.lock(), "lock efforts").push(eff.to_owned());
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
                    r#"{"decision":"RESET","plateau_score":92,"diagnosis":"plateaued"}"#,
                    20_000,
                    10_000,
                );
            } else {
                write_http_json_error(
                    &mut stream,
                    "404 Not Found",
                    json!({"error": {"message": "model not found", "type": "not_found_error"}}),
                );
                break;
            }
        }
    });

    let harness = Harness::new(&[r#"
if [ ! -f "$ROOT/leg1_ran" ]; then
    printf '1\n' > "$ROOT/leg1_ran"
    i=1
    while [ "$i" -le 8 ]; do
        printf '{"event":"tool","command":"true","at":1000}\n' >> "$session/journal.jsonl"
        i=$((i + 1))
    done
    read _ < "$ROOT/after_malformed.fifo"
    printf '{"event":"tool","command":"true","at":1005}\n' >> "$session/journal.jsonl"
    read _ < "$ROOT/submit_during_ref2.fifo"
    echo 15 > answer
    submit answer > /dev/null || exit 2
    idle
fi
if [ ! -f "$ROOT/leg2_once" ]; then
    printf '1\n' > "$ROOT/leg2_once"
    i=1
    while [ "$i" -le 8 ]; do
        printf '{"event":"tool","command":"true","at":2000}\n' >> "$session/journal.jsonl"
        i=$((i + 1))
    done
    exit 0
fi
idle
"#])
    .with("sandbox", json!("none"))
    .with("reasoning_effort", json!("low"))
    .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
    .with(
        "prices",
        json!({ "input": 10.0, "cached_input": 1.0, "output": 20.0 }),
    )
    .with(
        "relay",
        json!({ "leg_budget_dollars": 25.0, "referee_interval_seconds": 1 }),
    )
    .judge_json(json!({
        "sandbox": "none",
        "command": r#"printf '1\n' > "$PACKAGE/../judge_holding"; read _ < "$PACKAGE/../judge_open.fifo"; n=$(cat answer); echo "{\"valid\":true,\"measure\":$n,\"notes\":\"ok\"}""#,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": DEFAULT_MEMORY_BYTES,
    }));

    let after_malformed = harness.root.join("after_malformed.fifo");
    let submit_during_ref2 = harness.root.join("submit_during_ref2.fifo");
    let judge_open = harness.root.join("judge_open.fifo");
    for f in [&after_malformed, &submit_during_ref2, &judge_open] {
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
        must(seen_efforts.lock(), "lock efforts").as_slice(),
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
        "referee 2 RESET recorded while submission 1 still unsettled",
        || harness.events_named("referee_check").len() == 2,
    );
    assert!(
        harness.events_named("leg_reset").is_empty(),
        "reset must wait until in-flight submission 1 settles"
    );

    let j_jopen = release_fifo_async(&judge_open);
    while !(harness.events_named("leg_reset").len() == 1
        && harness.events_named("referee_check").len() >= 3)
    {
        if let Some(st) = must(child.try_wait(), "poll referee child") {
            let out = must(child.wait_with_output(), "read referee child");
            panic!(
                "referee child exited early ({st}): stdout={} stderr={} events={:?}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
                harness.events()
            );
        }
        steering_reliability_support::pause_poll();
    }
    assert_eq!(harness.events_named("leg_reset")[0]["reason"], "referee");
    let rc2 = &harness.events_named("referee_check")[2];
    assert_eq!(rc2["status"], "fatal_error");

    let _ = j_am.join();
    let _ = j_sub.join();
    let _ = j_ref2.join();
    let _ = j_jopen.join();
    let _ = must(harness.command("stop").output(), "stop harness");
    let _ = finished(child);
    let _ = std::fs::remove_dir_all(&sync_dir);

    let cap_h = Harness::new(&[r#"
if [ ! -f "$ROOT/cap_leg1_done" ]; then
    printf '1\n' > "$ROOT/cap_leg1_done"
    echo 9 > answer
    submit answer > /dev/null || exit 2
    printf '{"event":"model","turn":1,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0,"seconds":0.1}\n' >> "$session/journal.jsonl"
fi
idle
"#])
    .with("sandbox", json!("none"))
    .with(
        "prices",
        json!({ "input": 2.0, "cached_input": 0.0, "output": 2.0 }),
    )
    .with(
        "relay",
        json!({ "leg_budget_dollars": 1.0, "referee_interval_seconds": 3600 }),
    )
    .judge_json(json!({
        "sandbox": "none",
        "command": r#"printf '1\n' > "$PACKAGE/../cap_judging"; read _ < "$PACKAGE/../cap_open.fifo"; echo '{"valid":true,"measure":9,"notes":"ok"}'"#,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": DEFAULT_MEMORY_BYTES,
    }));
    let cap_open = cap_h.root.join("cap_open.fifo");
    mkfifo(&cap_open);
    let cap_child = cap_h.spawn();
    wait_for("agent_waiting_cap emitted while judge holds sub 1", || {
        cap_h.root.join("cap_judging").exists()
            && !cap_h.events_named("agent_waiting_cap").is_empty()
    });
    let cap_status = cap_h.status_json_on(&cap_h.run);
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
    let _ = must(cap_h.command("stop").output(), "stop cap_h");
    let _ = finished(cap_child);
}

#[test]
fn scaffold_catalog_validation_init_checks_and_test_judge_parity() {
    let root = next_temp_dir("scaffold-parity");
    let cfg_dir = root.join("cfg");
    must(std::fs::create_dir_all(&cfg_dir), "mkdir cfg");

    let cat_pkg = root.join("cat-pkg");
    let init_pkg_out = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &cfg_dir)
            .args([
                "init-package",
                cat_pkg.to_str().unwrap_or(""),
                "--objective",
                "catalog",
            ])
            .output(),
        "init-package catalog",
    );
    assert!(init_pkg_out.status.success());

    let no_rec_out = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &cfg_dir)
            .args(["test-judge", cat_pkg.to_str().unwrap_or("")])
            .output(),
        "test-judge missing record/",
    );
    assert_eq!(no_rec_out.status.code(), Some(1));
    let no_rec_err = String::from_utf8_lossy(&no_rec_out.stderr);
    assert!(
        no_rec_err.contains("no starting record directory")
            && no_rec_err.contains("<submission-dir>"),
        "expected improved missing-record diagnostic: {no_rec_err}"
    );

    for (idx, bad_payload) in [
        json!({"dedup_key": "bug\u{0007}bell", "severity": "high", "summary": "ok"}),
        json!({"dedup_key": "bug\u{007f}del", "severity": "high", "summary": "ok"}),
        json!({"dedup_key": "bug\u{0085}nel", "severity": "high", "summary": "ok"}),
        json!({"dedup_key": "clean/key", "severity": "high", "summary": "nul\u{0000}byte"}),
    ]
    .iter()
    .enumerate()
    {
        let sub_dir = root.join(format!("bad-cat-{idx}"));
        must(std::fs::create_dir_all(&sub_dir), "mkdir bad-cat");
        must(
            std::fs::write(sub_dir.join("finding.json"), bad_payload.to_string()),
            "write bad finding.json",
        );
        let tj = must(
            Command::new(env!("CARGO_BIN_EXE_smenos"))
                .env("SMENOS_CONFIG_DIR", &cfg_dir)
                .args([
                    "test-judge",
                    cat_pkg.to_str().unwrap_or(""),
                    sub_dir.to_str().unwrap_or(""),
                    "--json",
                ])
                .output(),
            "test-judge bad catalog payload",
        );
        assert_eq!(tj.status.code(), Some(1), "payload {idx} should fail");
        let parsed: Value = must(serde_json::from_slice(&tj.stdout), "parse tj json");
        assert_eq!(parsed["valid"], false);
        assert_eq!(parsed["failure_reason"], "invalid_submission");
    }

    let good_sub = root.join("good-cat");
    must(std::fs::create_dir_all(&good_sub), "mkdir good-cat");
    must(
        std::fs::write(
            good_sub.join("finding.json"),
            json!({"dedup_key": "auth/bypass", "severity": "high", "summary": "clean"}).to_string(),
        ),
        "write good finding.json",
    );
    let good_tj = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &cfg_dir)
            .args([
                "test-judge",
                cat_pkg.to_str().unwrap_or(""),
                good_sub.to_str().unwrap_or(""),
                "--json",
            ])
            .output(),
        "test-judge good catalog payload",
    );
    assert!(good_tj.status.success());

    let no_prices_init = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &cfg_dir)
            .args([
                "init",
                root.join("run-no-prices").to_str().unwrap_or(""),
                "--package",
                cat_pkg.to_str().unwrap_or(""),
                "--model",
                "custom-gpt",
            ])
            .output(),
        "init --model without --prices",
    );
    assert_eq!(no_prices_init.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&no_prices_init.stderr).contains("--prices"));

    let with_prices_init = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &cfg_dir)
            .args([
                "init",
                root.join("run-with-prices").to_str().unwrap_or(""),
                "--package",
                cat_pkg.to_str().unwrap_or(""),
                "--model",
                "custom-gpt",
                "--prices",
                "2.0,0.2,8.0",
            ])
            .output(),
        "init --model with --prices",
    );
    assert!(with_prices_init.status.success());

    let broken_pkg = root.join("broken-pkg");
    must(std::fs::create_dir_all(&broken_pkg), "mkdir broken-pkg");
    must(
        std::fs::write(broken_pkg.join("problem.md"), "Problem.\n"),
        "write problem",
    );
    must(
        std::fs::write(broken_pkg.join("judge.json"), "{not-json"),
        "write broken judge.json",
    );
    let broken_init = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &cfg_dir)
            .args([
                "init",
                root.join("run-broken").to_str().unwrap_or(""),
                "--package",
                broken_pkg.to_str().unwrap_or(""),
            ])
            .output(),
        "init on broken package",
    );
    assert_eq!(broken_init.status.code(), Some(1));
    assert!(!root.join("run-broken/config.json").exists());

    let parity_pkg = root.join("parity-pkg");
    let parity_sub = root.join("parity-sub");
    for d in [&parity_pkg, &parity_sub] {
        must(std::fs::create_dir_all(d), "mkdir parity dir");
    }
    must(
        std::fs::write(parity_pkg.join("problem.md"), "Problem.\n"),
        "write problem",
    );
    must(
        std::fs::write(
            parity_pkg.join("judge.json"),
            json!({
                "sandbox": "none",
                "command": r#"cat answer"#,
                "recheck": {
                    "command": r#"python3 - <<'PY'
import json, os
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
j["notes"] = j["notes"] + "+rechecked"
j["spend_dollars"] = 0.02
print(json.dumps(j))
PY"#,
                    "time_limit_seconds": 30,
                    "memory_bytes": DEFAULT_MEMORY_BYTES,
                },
                "objective": { "kind": "single-direction", "direction": "higher" },
                "time_limit_seconds": 30,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            })
            .to_string(),
        ),
        "write parity judge.json",
    );

    must(
        std::fs::write(
            parity_sub.join("answer"),
            json!({"valid": true, "measure": 10.0, "withdraws": [0], "notes": "cmd", "spend_dollars": 0.03}).to_string(),
        ),
        "write withdraw 0 without record/",
    );
    let w0_absent = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &cfg_dir)
            .args([
                "test-judge",
                parity_pkg.to_str().unwrap_or(""),
                parity_sub.to_str().unwrap_or(""),
                "--json",
            ])
            .output(),
        "test-judge withdraw [0] without record/",
    );
    assert_eq!(w0_absent.status.code(), Some(1));
    let w0_absent_val: Value = must(serde_json::from_slice(&w0_absent.stdout), "parse w0_absent");
    assert_eq!(w0_absent_val["failure_reason"], "invalid_withdrawal");

    must(
        std::fs::create_dir_all(parity_pkg.join("record")),
        "mkdir parity record",
    );
    must(
        std::fs::write(
            parity_pkg.join("record/answer"),
            json!({"valid": true, "measure": 1.0, "notes": "base"}).to_string(),
        ),
        "write parity baseline",
    );
    let w0_present = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &cfg_dir)
            .args([
                "test-judge",
                parity_pkg.to_str().unwrap_or(""),
                parity_sub.to_str().unwrap_or(""),
                "--json",
            ])
            .output(),
        "test-judge withdraw [0] with record/ + recheck",
    );
    assert!(
        w0_present.status.success(),
        "{}",
        String::from_utf8_lossy(&w0_present.stderr)
    );
    let w0_present_val: Value = must(
        serde_json::from_slice(&w0_present.stdout),
        "parse w0_present",
    );
    assert_eq!(w0_present_val["valid"], true);
    assert_eq!(w0_present_val["notes"], "cmd+rechecked");
    assert!((w0_present_val["spend_dollars"].as_f64().unwrap_or(0.0) - 0.05).abs() < 1e-9);

    let sig_pkg = root.join("sig-pkg");
    let sig_rec = sig_pkg.join("record");
    must(std::fs::create_dir_all(&sig_rec), "mkdir sig_rec");
    must(
        std::fs::write(sig_pkg.join("problem.md"), "Problem.\n"),
        "write sig problem",
    );
    let sig_fifo = root.join("sig_hold.fifo");
    mkfifo(&sig_fifo);
    must(
        std::fs::write(sig_rec.join("answer"), "1\n"),
        "write sig answer",
    );
    must(
        std::fs::write(
            sig_pkg.join("judge.json"),
            json!({
                "sandbox": "none",
                "command": format!(
                    "pwd > \"{}/judge_pwd\"; echo $$ > \"{}/judge_pid\"; exec 9<>\"{}\"; read _ <&9",
                    root.display(),
                    root.display(),
                    sig_fifo.display()
                ),
                "objective": { "kind": "single-direction", "direction": "higher" },
                "time_limit_seconds": 60,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            })
            .to_string(),
        ),
        "write sig judge.json",
    );
    let mut tj_child = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &cfg_dir)
            .args(["test-judge", sig_pkg.to_str().unwrap_or("")])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn(),
        "spawn test-judge for SIGTERM",
    );
    while !(root.join("judge_pwd").exists() && root.join("judge_pid").exists()) {
        if let Some(st) = must(tj_child.try_wait(), "poll tj_child") {
            let out = must(tj_child.wait_with_output(), "read tj_child");
            panic!(
                "tj_child exited early ({st}): stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        steering_reliability_support::pause_poll();
    }
    let work_pwd = std::path::PathBuf::from(read_text(&root.join("judge_pwd")).trim());
    let scratch_dir = must(
        work_pwd
            .ancestors()
            .nth(3)
            .ok_or("missing scratch ancestor"),
        "resolve scratch_dir",
    )
    .to_path_buf();
    assert!(scratch_dir.exists());
    let judge_pid: u32 = must(
        read_text(&root.join("judge_pid")).trim().parse(),
        "parse judge_pid",
    );
    send_signal(tj_child.id(), "TERM");
    let _ = exited(&mut tj_child);
    wait_for(
        "scratch_dir removed and judge child killed after SIGTERM",
        || {
            let proc_gone = !Path::new(&format!("/proc/{judge_pid}")).exists();
            !scratch_dir.exists() && proc_gone
        },
    );

    let bad_rec_pkg = root.join("bad-rec-pkg");
    must(
        std::fs::create_dir_all(bad_rec_pkg.join("record")),
        "mkdir bad-rec-pkg/record",
    );
    must(
        std::fs::write(bad_rec_pkg.join("problem.md"), "Problem.\n"),
        "write problem",
    );
    must(
        std::fs::write(
            bad_rec_pkg.join("record/answer"),
            json!({"valid": false, "notes": "bad seed"}).to_string(),
        ),
        "write bad seed",
    );
    must(
        std::fs::write(
            bad_rec_pkg.join("judge.json"),
            json!({
                "sandbox": "none",
                "command": "cat answer",
                "objective": { "kind": "single-direction", "direction": "higher" },
                "time_limit_seconds": 30,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            })
            .to_string(),
        ),
        "write judge.json",
    );
    let bad_rec_h = Harness::new(&["exit 0"])
        .with("package", json!(bad_rec_pkg))
        .with("sandbox", json!("none"));
    bad_rec_h.config_write();
    let failed_start = must(
        bad_rec_h.command("run").stdin(Stdio::null()).output(),
        "run with bad starting record",
    );
    assert_eq!(failed_start.status.code(), Some(1));
    assert!(
        !bad_rec_h.run.join("results/package/0").exists(),
        "failed starting record check must clean results/package/0"
    );

    let _ = std::fs::remove_dir_all(&root);
}
