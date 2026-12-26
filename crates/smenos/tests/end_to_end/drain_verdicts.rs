use super::*;

#[test]
fn swarm_drain_settles_pending_submissions_without_spawning_workers() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let judge_cmd = r#"set -f; set -- $(cat answer)
if [ -e "$PACKAGE/judge-limit" ]; then
  until [ -e "$PACKAGE/trigger-limit" ]; do sleep 0.02; done
  python3 -c 'import os,socket; s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect(os.environ["SMENOS_PROXY_SOCKET"]); s.sendall(b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"); s.recv(4096); s.close()'
  cat "$PACKAGE/judge-limit" >&2
  exit 3
fi
touch "$PACKAGE/started-$1"
until [ -e "$PACKAGE/open-$1" ]; do sleep 0.02; done
echo "{\"status\":\"valid\",\"score\":$2,\"feedback\":\"ok\"}""#;

    let swarm = Swarm::new(&[
        r#"
echo start >> starts
echo 'a 10' > answer
submit answer > sub1 || exit 2
idle"#,
        r#"
await test -e "$PACKAGE/a-started"
echo 'b 5' > answer
submit answer > sub2 || exit 2
idle"#,
    ])
    .with("sandbox", json!("bwrap"))
    .judge_concurrency(1)
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .enable_judge_limit();

    std::fs::write(swarm.package.join("judge-limit"), "judge quota exhausted\n")
        .expect("set judge limit");
    let run_child = swarm.spawn();
    wait_for("first judge started", || swarm.run.join("judge/1").exists());
    swarm.public_gate("a-started", "");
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
    assert_eq!(swarm.events_named("agent_start").len(), 2);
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
        status_draining.contains("\n1\t-\tmodel-under-test\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{status_draining}"
    );

    for bad_during_drain in [
        &["--add-minutes", "5"][..],
        &["--budget-dollars", "20"][..],
        &["--add-minutes", "5", "--judge-budget-dollars", "25"][..],
        &["--budget-dollars", "20", "--judge-budget-dollars", "25"][..],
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
        .args(["--judge-budget-dollars", "25"])
        .output()
        .expect("extend judge_budget_dollars during drain");
    assert!(
        extend_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&extend_ok.stderr)
    );
    let extend_stdout = String::from_utf8_lossy(&extend_ok.stdout);
    assert!(
        extend_stdout.contains("0.0 min remaining")
            && extend_stdout.contains("judge_budget $25.00"),
        "{extend_stdout}"
    );

    std::fs::write(swarm.package.join("open-a"), "").expect("open a");
    wait_for("second judge launched during drain", || {
        swarm.package.join("started-b").exists()
    });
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
    assert_eq!(swarm.events_named("agent_start").len(), 2);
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
    assert_eq!(
        swarm.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 5.0)
    );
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
    let arm_402 = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let arm_bg = Arc::clone(&arm_402);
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
            if arm_bg.load(std::sync::atomic::Ordering::SeqCst) {
                let resp_body = r#"{"error":{"code":402,"message":"judge proxy limit"}}"#;
                let resp = format!(
                    "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                seen_bg.lock().expect("seen").push(auth);
                let resp_body = r#"{"ok":true,"usage":{"prompt_tokens":10,"completion_tokens":5}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            let _ = stream.flush();
        }
    });

    let proxy_judge_cmd = r#"python3 - <<'PY'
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
if b"402 Payment Required" in reply:
    sys.stderr.write("judge proxy limit\n")
    sys.exit(3)
if b"200 OK" not in reply or b'"ok":true' not in reply:
    sys.stderr.write(f"unexpected reply: {reply!r}\n")
    sys.exit(2)
print('{"status":"valid","score":4,"feedback":"via proxy"}')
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
    proxy_swarm.add_account("openrouter", r#"{"api_key":"sk-or-drain-judge-token"}"#);
    let proxy_swarm = proxy_swarm
        .with(
            "judge_model",
            json!({
                "provider": "openrouter",
                "model": "openai/gpt-5",
                "api_base": format!("http://127.0.0.1:{port}/api/v1"),
                "account": "openrouter",
                "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
                "timeout_seconds": 30,
            }),
        )
        .with("judge_budget_dollars", json!(5.0));

    proxy_swarm.ended("judge_usage_limit");
    arm_402.store(false, std::sync::atomic::Ordering::SeqCst);
    std::fs::remove_dir_all(proxy_swarm.root.join("smenos-config/accounts/openai"))
        .expect("remove agent account dir");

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
            "feedback": "via proxy",
        })
    );
    let auths = seen_auths.lock().expect("seen auths");
    assert_eq!(auths.len(), 1);
    assert_eq!(auths[0].as_deref(), Some("Bearer sk-or-drain-judge-token"));
}

#[test]
fn swarm_drain_max_submissions_bounds_drain_and_preserves_remaining_for_resume() {
    let judge_cmd = r#"set -f; set -- $(cat answer)
sub_id=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["submission_id"])')
if [ -e "$PACKAGE/judge-limit" ]; then
  until [ -e "$PACKAGE/trigger-limit" ]; do sleep 0.02; done
  python3 -c 'import os,socket; p=os.environ["SMENOS_PROXY_SOCKET"]; os.chdir(os.path.dirname(p)); s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect("./"+os.path.basename(p)); s.sendall(b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"); s.recv(4096); s.close()'
  cat "$PACKAGE/judge-limit" >&2
  exit 3
fi
echo "$sub_id" >> "$PACKAGE/judged-log"
if [ -e "$PACKAGE/gated" ]; then
  touch "$PACKAGE/started-$1"
  until [ -e "$PACKAGE/open-$1" ]; do sleep 0.02; done
fi
echo "{\"status\":\"valid\",\"score\":$2,\"feedback\":\"ok\"}""#;

    let swarm = Swarm::new(&[
        r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'a 30' > answer
  submit answer > sub1 || exit 2
  touch "$ROOT/r1"
  idle
fi
exit 1"#,
        r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  await test -e "$ROOT/r1"
  echo 'b 20' > answer
  submit answer > sub2 || exit 2
  touch "$ROOT/r2"
  idle
fi
exit 1"#,
        r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  await test -e "$ROOT/r2"
  echo 'c 10' > answer
  submit answer > sub3 || exit 2
  idle
fi
await judged 1
exit 1"#,
    ])
    .judge_concurrency(1)
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }))
    .enable_judge_limit();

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
        .args(["--max-submissions=1"])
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
    assert_eq!(swarm.events_named("agent_start").len(), 3);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 30.0));
    assert!(!swarm.run.join("results/2/2.json").exists());
    assert!(!swarm.run.join("results/3/3.json").exists());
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

    std::fs::write(swarm.package.join("gated"), "").expect("enable gates");
    let mut interrupt_drain = swarm
        .command("drain")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start interruptible drain");
    wait_for("submission 2 started in drain", || {
        swarm.package.join("started-b").exists()
    });
    assert!(!swarm.package.join("started-c").exists());

    signal(&interrupt_drain, "TERM");
    let drain_status = exited(&mut interrupt_drain);
    assert_eq!(drain_status.signal(), Some(15));
    wait_for("drain supervisor entered Ending after SIGTERM", || {
        let probe = swarm
            .command("extend")
            .args(["--judge-budget-dollars", "20"])
            .output()
            .expect("probe extend");
        let stderr = String::from_utf8_lossy(&probe.stderr);
        probe.status.code() == Some(1) && stderr.contains("already ending")
    });
    std::fs::write(swarm.package.join("open-b"), "").expect("open gate b");
    wait_for(
        "interrupted drain finished settling in-flight sub 2",
        || swarm.events_named("end").len() == 3 && !swarm.run.join("control.sock").exists(),
    );
    assert_eq!(swarm.last_end()["reason"], "interrupted");
    assert_eq!(swarm.events_named("agent_start").len(), 3);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    assert_eq!(
        swarm.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 20.0)
    );
    assert!(!swarm.package.join("started-c").exists());
    assert!(!swarm.run.join("results/3/3.json").exists());
    assert!(swarm.status().contains("\nsubmissions\t2 (1 pending)\n"));

    std::fs::write(swarm.package.join("open-c"), "").expect("open gate c");
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.result("3", 3),
        valid_leg(3, json!(3), json!(1), json!(1), 10.0)
    );
    assert_eq!(read(&swarm.run.join("record/answer")), "c 10\n");
    assert_eq!(read(&swarm.package.join("judged-log")), "1\n2\n3\n");
    let status_final = swarm.status();
    assert!(
        status_final.contains("\nsubmissions\t3\n"),
        "{status_final}"
    );
    assert!(!status_final.contains("pending)"), "{status_final}");
}

#[test]
fn swarm_drain_zero_pending_and_invalid_args() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
touch "$ROOT/ready"
idle"#])
    .with("context_window_tokens", json!(10_000_000))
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
        &["--max-submissions", "abc"],
        &["--max-submissions", "1", "--max-submissions", "2"],
        &["--unknown", "1"],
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
    assert_eq!(ends.as_slice(), ["budget", "interrupted", "drained"]);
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

submit_and_record 1 '{"status":"valid","key":"bug/one","feedback":"real bug"}'
submit_and_record 2 '{"status":"invalid","code":"missing_report","feedback":"missing report"}'
submit_and_record 3 'crash'
submit_and_record 4 'not json'
submit_and_record 5 '{"status":"valid","key":"bug/two","withdraws":[99],"feedback":"bad withdraw"}'
submit_and_record 6 '{"status":"invalid","code":"bad code","feedback":"whitespace code"}'

results > list_results
exit 1
"#])
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_cmd,
        "objective": { "kind": "catalog" },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }));

    swarm.ended("agents_ended");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "{r1}");
    assert!(
        r1.get("code").is_none() && r1.get("fault").is_none(),
        "{r1}"
    );

    let result_events = swarm.events_named("result");
    assert_eq!(result_events.len(), 6);

    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "invalid", "result 2: {r2}");
    assert_eq!(r2["code"], "missing_report", "result 2: {r2}");
    let ev2 = result_events
        .iter()
        .find(|e| e["number"] == 2)
        .expect("event");
    assert_eq!(ev2["verdict"], "invalid");
    assert_eq!(ev2["code"], "missing_report");
    let inbox2 = read(&swarm.work(1, "verdict-2"));
    assert!(
        inbox2.starts_with("Submission 2 is invalid (missing_report). Feedback: "),
        "result 2 inbox: {inbox2}"
    );

    for (number, fault) in [
        (3_u64, "judge_error"),
        (4, "invalid_output"),
        (5, "invalid_withdrawal"),
        (6, "invalid_output"),
    ] {
        let res = swarm.result("1", number);
        assert_eq!(res["verdict"], "judge_fault", "result {number}: {res}");
        assert_eq!(res["fault"], fault, "result {number}: {res}");
        let ev = result_events
            .iter()
            .find(|e| e["number"] == number)
            .expect("event");
        assert_eq!(ev["verdict"], "judge_fault");
        assert_eq!(ev["fault"], fault);
        let inbox = read(&swarm.work(1, &format!("verdict-{number}")));
        assert!(
            inbox.starts_with(&format!(
                "Submission {number} hit a judge fault ({fault}). Feedback: "
            )),
            "result {number} inbox: {inbox}"
        );
    }

    let list_results = read(&swarm.work(1, "list_results"));
    for expected_prefix in [
        "6\tjudge_fault (invalid_output)\t-\t-\t",
        "5\tjudge_fault (invalid_withdrawal)\t-\t-\t",
        "4\tjudge_fault (invalid_output)\t-\t-\t",
        "3\tjudge_fault (judge_error)\t-\t-\t",
        "2\tinvalid (missing_report)\t-\t-\t",
    ] {
        assert!(
            list_results
                .lines()
                .any(|line| line.starts_with(expected_prefix)),
            "missing `{expected_prefix}` in:\n{list_results}"
        );
    }

    let status = swarm.status();
    assert!(
        status
            .contains("\nsubmissions\t6 (invalid_output=2, invalid_withdrawal=1, judge_error=1)\n"),
        "{status}"
    );
}

#[test]
fn smenos_drain_succeeds_when_agent_journal_exceeds_read_limit_with_proxy_usage() {
    let (port, _seen) = spawn_concurrent_mock_model_server(move |_body, index| {
        if index == 0 {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "call_submit",
                    "echo 'limit 10' > answer && submit answer",
                    1000,
                    0,
                    50,
                ),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("submitted", 1000, 0, 10),
            )
        }
    });

    let mut swarm = Swarm::new(&["exit 1"])
        .with("sandbox", json!("none"))
        .with("minutes", json!(5.0))
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
        .with("agents", json!(1))
        .enable_judge_limit();
    swarm.test_agent_program = None;

    std::fs::write(swarm.package.join("judge-limit"), "quota hit\n").expect("set judge-limit");
    swarm.ended("judge_usage_limit");
    assert!(
        swarm.run.join("proxy-usage/1.json").is_file(),
        "builtin run must persist authoritative proxy-usage/1.json"
    );

    let agent_journal = swarm.run.join("agents/1/journal.jsonl");
    let tool_line =
        b"{\"event\":\"tool\",\"at\":1,\"command\":\"true\",\"exit\":0,\"killed\":false,\"seconds\":0}\n";
    let repeat = (16 * 1024 * 1024 / tool_line.len()) + 64;
    let mut bloated = Vec::with_capacity(repeat * tool_line.len());
    for _ in 0..repeat {
        bloated.extend_from_slice(tool_line);
    }
    std::fs::write(&agent_journal, &bloated).expect("write >16 MiB untrusted agent journal");

    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear judge-limit");
    let drain_out = finished(swarm.start("drain"));
    assert!(
        drain_out.status.success(),
        "smenos drain must not be bricked by >16 MiB untrusted agent journal when proxy-usage exists: {}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain_out.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 10.0));
}
