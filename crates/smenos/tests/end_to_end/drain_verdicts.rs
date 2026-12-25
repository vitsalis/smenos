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
        "echo start >> starts; echo 'a 30' > answer; submit answer > sub1 || exit 2; touch \"$ROOT/s1\"; idle",
        "await test -e \"$ROOT/s1\"; echo 'b 20' > answer; submit answer > sub2 || exit 2; touch \"$ROOT/s2\"; idle",
        "await test -e \"$ROOT/s2\"; echo 'c 10' > answer; submit answer > sub3 || exit 2; idle",
    ])
    .judge_concurrency(2)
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
    assert_eq!(swarm.events_named("agent_start").len(), 3);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    assert_eq!(
        swarm.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 20.0)
    );
    assert_eq!(
        swarm.result("3", 3),
        valid_leg(3, json!(3), json!(1), json!(1), 10.0)
    );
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

    let resume_swarm = Swarm::new(&[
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
    assert!(!resume_swarm.run.join("results/2/2.json").exists());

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
            .args(["--judge-budget-dollars", "20"])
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
    assert_eq!(
        resume_swarm.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 20.0)
    );
    assert!(!resume_swarm.package.join("started-c").exists());
    assert!(!resume_swarm.run.join("results/3/3.json").exists());
    assert!(
        resume_swarm
            .status()
            .contains("\nsubmissions\t2 (1 pending)\n")
    );

    std::fs::write(resume_swarm.package.join("open-c"), "").expect("open gate c");
    resume_swarm.continued("agents_ended");
    assert_eq!(
        resume_swarm.result("3", 3),
        valid_leg(3, json!(3), json!(1), json!(1), 10.0)
    );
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

submit_and_record 1 '{"status":"valid","key":"bug/one","feedback":"real bug"}'
submit_and_record 2 '{"status":"invalid","feedback":"weak poc"}'
submit_and_record 3 '{"status":"invalid","code":"missing_report","feedback":"missing report"}'
submit_and_record 4 'crash'
submit_and_record 5 'not json'
submit_and_record 6 'timeout'
submit_and_record 7 '{"status":"valid","key":"bug/one","feedback":"dup"}'
submit_and_record 8 '{"status":"valid","key":"bug/two","withdraws":[99],"feedback":"bad withdraw"}'
submit_and_record 9 '{"status":"invalid","withdraws":[1],"feedback":"spoofed"}'
submit_and_record 10 '{"status":"invalid","code":"bad code","feedback":"whitespace code"}'

results > list_results
exit 1
"#])
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_cmd,
        "objective": { "kind": "catalog" },
        "time_limit_seconds": 1,
        "memory_bytes": 67108864,
    }));

    swarm.ended("agents_ended");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "{r1}");
    assert!(
        r1.get("code").is_none() && r1.get("fault").is_none(),
        "{r1}"
    );
    assert!(!swarm.run.join("results-meta").exists());

    let result_events = swarm.events_named("result");
    assert_eq!(result_events.len(), 10);

    assert_eq!(swarm.result("1", 2)["verdict"], "invalid");
    assert!(swarm.result("1", 2).get("code").is_none());
    assert!(
        read(&swarm.work(1, "verdict-2"))
            .starts_with("Submission 2 is invalid. Feedback: \"weak poc\"")
    );

    for (number, code) in [(3_u64, "missing_report"), (7, "duplicate_key")] {
        let res = swarm.result("1", number);
        assert_eq!(res["verdict"], "invalid", "result {number}: {res}");
        assert_eq!(res["code"], code, "result {number}: {res}");
        let ev = result_events
            .iter()
            .find(|e| e["number"] == number)
            .expect("event");
        assert_eq!(ev["verdict"], "invalid");
        assert_eq!(ev["code"], code);
        let inbox = read(&swarm.work(1, &format!("verdict-{number}")));
        assert!(
            inbox.starts_with(&format!(
                "Submission {number} is invalid ({code}). Feedback: "
            )),
            "result {number} inbox: {inbox}"
        );
    }

    for (number, fault) in [
        (4_u64, "judge_error"),
        (5, "invalid_output"),
        (6, "judge_timeout"),
        (8, "invalid_withdrawal"),
        (9, "invalid_output"),
        (10, "invalid_output"),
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
        "10\tjudge_fault (invalid_output)\t-\t-\t",
        "9\tjudge_fault (invalid_output)\t-\t-\t",
        "8\tjudge_fault (invalid_withdrawal)\t-\t-\t",
        "7\tinvalid (duplicate_key)\t-\t-\t",
        "6\tjudge_fault (judge_timeout)\t-\t-\t",
        "5\tjudge_fault (invalid_output)\t-\t-\t",
        "4\tjudge_fault (judge_error)\t-\t-\t",
        "3\tinvalid (missing_report)\t-\t-\t",
        "2\tinvalid\t-\t-\t",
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
        status.contains(
            "\nsubmissions\t10 (invalid_output=3, invalid_withdrawal=1, judge_error=1, judge_timeout=1)\n"
        ),
        "{status}"
    );
}
