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
    .with("context_window_tokens", json!(10_000_000))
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
