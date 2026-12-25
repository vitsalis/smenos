use super::*;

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
    assert!(
        stdout1.contains("extended current part to 2.0 min"),
        "{stdout1}"
    );
    assert!(stdout1.contains("budget $1.00"), "{stdout1}");
    assert_eq!(read(&swarm.run.join("config.json")), config_before);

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

    let persisted_cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("persisted config");
    assert_eq!(persisted_cfg["budget_dollars"], json!(4.0));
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
    let final_cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("final config");
    assert_eq!(final_cfg["budget_dollars"], json!(4.0));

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
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
        .env("SMENOS_TEST_AGENT_PROGRAM", swarm.root.join("agent.sh"))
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
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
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
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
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
fn swarm_extend_preserves_finished_and_waiting_agents() {
    let swarm = Swarm::new(&[
        r#"
touch "$ROOT/a1-ready"
idle"#,
        "exit 0",
        "echo crash >&2; exit 1",
    ])
    .allow_restarts()
    .with_continue_wait(Some(60))
    .with("minutes", json!(0.51));

    let child = swarm.spawn();
    wait_for(
        "agent 1 ready, agent 2 finished, agent 3 waiting restart",
        || {
            swarm.root.join("a1-ready").exists()
                && swarm.run.join("control.sock").exists()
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
    let persisted: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("persisted config");
    assert_eq!(persisted["budget_dollars"], json!(20.0));

    let time_extend = swarm
        .command("extend")
        .args(["--add-minutes", "1.0"])
        .output()
        .expect("time extend");
    assert!(
        time_extend.status.success(),
        "{}",
        String::from_utf8_lossy(&time_extend.stderr)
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

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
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
    let swarm = Swarm::new(&[
        "echo 'hold a 10' > answer; submit answer > sub1; idle",
        "await test -e \"$PACKAGE/started-a\"; echo 'hold b 20' > answer; submit answer > sub2; touch \"$ROOT/s2\"; idle",
        "await test -e \"$ROOT/s2\"; echo 'hold c 30' > answer; submit answer > sub3; touch \"$ROOT/s3\"; idle",
        "await test -e \"$ROOT/s3\"; echo 'hold d 40' > answer; submit answer > sub4; idle",
        "await test -e \"$ROOT/submit-e\"; echo 'hold e 50' > answer; submit answer > sub5; idle",
    ])
    .with("minutes", json!(1.0))
    .with("budget_dollars", json!(10.0))
    .with("judge_concurrency", json!(1));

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
        ramp_up_stdout.contains("judge_concurrency 3"),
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
    let mid_cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("mid config");
    assert_eq!(mid_cfg["judge_concurrency"], json!(3));
    assert_eq!(swarm.events_named("agent_start").len(), 5);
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
    assert!(!swarm.run.join("results/2/2.json").exists());
    assert!(!swarm.run.join("results/3/3.json").exists());
    assert!(!swarm.run.join("judge/4").exists());
    assert!(!swarm.package.join("started-d").exists());

    std::fs::write(swarm.package.join("open-b"), "").expect("open gate b");
    wait_for("submission 2 finished while c keeps running", || {
        swarm.run.join("results/2/2.json").exists()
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
    assert!(!swarm.run.join("results/3/3.json").exists());
    assert!(!swarm.run.join("judge/4").exists());
    assert!(!swarm.package.join("started-d").exists());

    std::fs::write(swarm.package.join("open-c"), "").expect("open gate c");
    wait_for("submission 3 finished and submission 4 started", || {
        swarm.run.join("results/3/3.json").exists() && swarm.package.join("started-d").exists()
    });
    assert!(swarm.run.join("judge/4").exists());
    assert!(!swarm.run.join("judge/5").exists());
    assert!(!swarm.package.join("started-e").exists());

    std::fs::write(swarm.package.join("open-d"), "").expect("open gate d");
    wait_for("submission 4 finished and submission 5 started", || {
        swarm.run.join("results/4/4.json").exists() && swarm.package.join("started-e").exists()
    });
    std::fs::write(swarm.package.join("open-e"), "").expect("open gate e");
    wait_for("submission 5 finished", || {
        swarm.run.join("results/5/5.json").exists()
    });

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");

    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 10.0));
    assert_eq!(
        swarm.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 20.0)
    );
    assert_eq!(
        swarm.result("3", 3),
        valid_leg(3, json!(3), json!(1), json!(1), 30.0)
    );
    assert_eq!(
        swarm.result("4", 4),
        valid_leg(4, json!(4), json!(1), json!(1), 40.0)
    );
    assert_eq!(
        swarm.result("5", 5),
        valid_leg(5, json!(5), json!(1), json!(1), 50.0)
    );
    let final_cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("final config");
    assert_eq!(final_cfg.get("judge_concurrency"), None);
    assert!(config_before.contains("\"judge_concurrency\":1"));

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
    let deadline = Swarm::new(&[
        "echo \"$$\" > \"$ROOT/agent-pid\"; echo 'hold a 1' > answer; submit answer > sub1; idle",
        "await test -e \"$PACKAGE/started-a\"; echo 'hold b 2' > answer; submit answer > sub2; touch \"$ROOT/s2\"; idle",
        "await test -e \"$ROOT/s2\"; echo 'hold c 3' > answer; submit answer > sub3; touch \"$ROOT/submitted\"; idle",
    ])
    .with("minutes", json!(0.05))
    .with("judge_concurrency", json!(1));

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
    assert_eq!(
        deadline.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 2.0)
    );
    assert_eq!(
        deadline.result("3", 3),
        valid_leg(3, json!(3), json!(1), json!(1), 3.0)
    );
    assert!(!deadline.run.join("control.sock").exists());
    assert!(deadline.status().starts_with("run\tended: time\n"));

    let drain_down = Swarm::new(&[
        "echo \"$$\" > \"$ROOT/agent-pid\"; echo 'hold a 1' > answer; submit answer > sub1; idle",
        "await test -e \"$PACKAGE/started-a\"; echo 'hold b 2' > answer; submit answer > sub2; idle",
        "await test -e \"$PACKAGE/started-b\"; echo 'hold c 3' > answer; submit answer > sub3; idle",
        r#"await test -e "$PACKAGE/started-c"
echo 'hold d 4' > answer; submit answer > sub4
printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
idle"#,
    ])
    .with("minutes", json!(1.0))
    .with("budget_dollars", json!(1.0))
    .with("judge_concurrency", json!(3));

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
        drain_down.run.join("results/2/2.json").exists()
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
        drain_down.run.join("results/3/3.json").exists()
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
    assert_eq!(
        drain_down.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 2.0)
    );
    assert_eq!(
        drain_down.result("3", 3),
        valid_leg(3, json!(3), json!(1), json!(1), 3.0)
    );
    assert_eq!(
        drain_down.result("4", 4),
        valid_leg(4, json!(4), json!(1), json!(1), 4.0)
    );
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

    let persisted: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("persisted config");
    assert_eq!(persisted["budget_dollars"], json!(15.0));
    assert_eq!(persisted["judge_concurrency"], json!(2));

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");

    std::fs::write(swarm.root.join("part2"), "").expect("mark part 2");
    let child2 = swarm
        .command("continue")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("continue with persisted judge_concurrency");
    wait_for("part 2 launches both judges x and y concurrently", || {
        swarm.root.join("part2-submitted").exists()
            && swarm.events_named("submission").len() == 2
            && swarm.package.join("started-x").exists()
            && swarm.package.join("started-y").exists()
    });
    assert!(swarm.run.join("judge/1").exists());
    assert!(swarm.run.join("judge/2").exists());

    std::fs::write(swarm.package.join("open-x"), "").expect("open x");
    std::fs::write(swarm.package.join("open-y"), "").expect("open y");
    wait_for("part 2 judges x and y finish", || {
        swarm.run.join("results/1/1.json").exists() && swarm.run.join("results/1/2.json").exists()
    });

    signal(&child2, "TERM");
    finished(child2);
    wait_for("part 2 ended", || swarm.events_named("end").len() == 2);
}
