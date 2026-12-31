use super::*;

#[track_caller]
fn extend_ok(swarm: &Swarm, args: &[&str]) -> String {
    let out = swarm
        .command("extend")
        .args(args)
        .output()
        .expect("run extend");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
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

    let stdout1 = extend_ok(&swarm, &["--add-minutes", "1.0"]);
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

    let _ = extend_ok(&swarm, &["--add-minutes", "0.5", "--budget-dollars", "2.5"]);
    let status2 = swarm.status();
    assert!(status2.contains(" / 2.5 min\n"), "{status2}");
    assert!(status2.contains("\nspend\t$0.00 / $2.50\n"), "{status2}");

    let _ = extend_ok(&swarm, &["--budget-dollars", "4.0"]);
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
        .join("a-very-long-run-directory-name-segment-one-exceeding-sun-path")
        .join("a-very-long-run-directory-name-segment-two-exceeding-sun-path");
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
    std::fs::remove_file(swarm.root.join("ready")).expect("remove ready sentinel");
    std::fs::remove_file(swarm.root.join("spend-1")).expect("remove spend-1 sentinel");
    std::fs::remove_file(swarm.root.join("spend-2")).expect("remove spend-2 sentinel");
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
        if long_dir.join("control.sock").exists() {
            return false;
        }
        let Ok(journal) = std::fs::read_to_string(long_dir.join("journal.jsonl")) else {
            return false;
        };
        let has_end = journal
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|ev| ev["event"] == "end" && ev["reason"] == "interrupted");
        if !has_end {
            return false;
        }
        let Ok(dir) = std::fs::File::open(&long_dir) else {
            return false;
        };
        if dir.try_lock().is_ok() {
            let _ = dir.unlock();
            true
        } else {
            false
        }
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

    let _ = extend_ok(&swarm, &["--budget-dollars", "20.0"]);
    let persisted: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("persisted config");
    assert_eq!(persisted["budget_dollars"], json!(20.0));

    let _ = extend_ok(&swarm, &["--add-minutes", "2.5"]);
    let _ = extend_ok(&swarm, &["--budget-dollars", "25.0"]);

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
    .with("sandbox", json!(HOST_SANDBOX))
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

    let _ = extend_ok(&swarm, &["--add-minutes", "1.0"]);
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

    let missing_run = swarm_command()
        .arg("extend")
        .output()
        .expect("extend no args");
    assert_eq!(missing_run.status.code(), Some(2));

    for (bad_args, expected_err) in [
        (&[][..], "give at least one of"),
        (&["--unknown", "1"], "unknown flag"),
        (&["extra"], "unexpected argument"),
        (&["--add-minutes"], "--add-minutes requires a value"),
        (&["--budget-dollars"], "--budget-dollars requires a value"),
        (
            &["--add-minutes", "1", "--add-minutes", "2"],
            "--add-minutes was given more than once",
        ),
        (
            &["--budget-dollars", "20", "--budget-dollars", "30"],
            "--budget-dollars was given more than once",
        ),
        (&["--add-minutes", "0"], "finite number above zero"),
        (&["--add-minutes", "-5"], "finite number above zero"),
        (&["--add-minutes", "NaN"], "finite number above zero"),
        (&["--add-minutes", "inf"], "finite number above zero"),
        (&["--add-minutes", "1e308"], "too large to time"),
        (&["--add-minutes", "1e-300"], "too small to time"),
        (&["--budget-dollars", "0"], "finite number above zero"),
        (&["--budget-dollars", "-1"], "finite number above zero"),
    ] {
        let stderr = swarm.refuses("extend", bad_args);
        assert!(
            stderr.starts_with("smenos: ")
                && !stderr.contains("not active")
                && stderr.contains(expected_err),
            "expected {expected_err:?} for {bad_args:?}, got {stderr:?}"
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

    let empty_stream = with_short_socket_path(&stale_path, |path| {
        std::os::unix::net::UnixStream::connect(path).expect("connect empty")
    });
    drop(empty_stream);

    let _ = extend_ok(
        &swarm,
        &["--add-minutes", "1.0", "--budget-dollars", "15.0"],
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
}

#[test]
fn replace_does_not_block_or_retire_offline_while_run_lock_held_without_control_socket() {
    let swarm = Swarm::new(&[
        r#"printf '{"event":"tool","at":1000,"command":"true","exit":0}\n' >> "$session/journal.jsonl"; exit 1"#,
    ])
    .with("minutes", json!(5.0));
    swarm.ended("agents_ended");
    assert!(swarm.run.join("agents/1").is_dir());

    let lock_file = std::fs::File::open(&swarm.run).expect("open run dir for flock");
    lock_file.lock().expect("acquire exclusive run lock");

    let mut rep_child = swarm
        .command("replace")
        .arg("1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn flagless replace while locked");

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut exited_status = None;
    while Instant::now() < deadline {
        if let Some(status) = rep_child.try_wait().expect("poll replace child") {
            exited_status = Some(status);
            break;
        }
        std::thread::yield_now();
    }
    if exited_status.is_none() {
        let _ = rep_child.kill();
        let _ = rep_child.wait();
        panic!(
            "smenos replace blocked unboundedly while run dir lock was held without control.sock"
        );
    }
    let out = rep_child
        .wait_with_output()
        .expect("collect replace output");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("locked") || stderr.contains("control socket"),
        "expected typed lock/control-socket error, got: {stderr}"
    );
    drop(lock_file);
    assert!(
        swarm.run.join("agents/1").is_dir(),
        "locked replace must not retire session offline"
    );
}

#[test]
fn modify_brief_updates_do_not_pollute_shared_brief_or_defeat_rollback() {
    let swarm = Swarm::new(&["touch $ROOT/a1-ready; idle", "touch $ROOT/a2-ready; idle"])
        .with("minutes", json!(5.0));
    let shared_brief = swarm.brief("shared.md", b"Shared brief v1\n");
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "alpha", "brief": &shared_brief },
            { "name": "beta", "brief": &shared_brief }
        ]),
    );

    let child = swarm.spawn();
    wait_for("both agents ready", || {
        swarm.root.join("a1-ready").exists()
            && swarm.root.join("a2-ready").exists()
            && swarm.run.join("control.sock").exists()
    });

    std::fs::write(&shared_brief, "Shared brief v2\n").expect("edit shared brief v2");
    let mod1 = swarm
        .command("modify")
        .args(["1", "--brief", shared_brief.to_str().expect("utf8 brief")])
        .output()
        .expect("modify agent 1 brief");
    assert!(
        mod1.status.success(),
        "{}",
        String::from_utf8_lossy(&mod1.stderr)
    );
    assert!(read(&swarm.run.join("agents/1/task.md")).contains("Shared brief v2"));

    let ping2 = swarm
        .command("modify")
        .args(["2", "--message", "ping beta"])
        .output()
        .expect("modify agent 2 message only");
    assert!(
        ping2.status.success(),
        "{}",
        String::from_utf8_lossy(&ping2.stderr)
    );
    let a2_task = read(&swarm.run.join("agents/2/task.md"));
    assert!(
        a2_task.contains("Shared brief v1") && !a2_task.contains("Shared brief v2"),
        "modifying agent 1 brief must not pollute agent 2: {a2_task}"
    );

    std::fs::write(&shared_brief, "Shared brief v3\n").expect("edit shared brief v3");
    let inbox2 = swarm.run.join("agents/2/inbox");
    std::fs::set_permissions(&inbox2, std::fs::Permissions::from_mode(0o500))
        .expect("make agent 2 inbox read-only");
    let mod2_err = swarm.refuses(
        "modify",
        &[
            "2",
            "--brief",
            shared_brief.to_str().expect("utf8 brief"),
            "--message",
            "should fail",
        ],
    );
    assert!(!mod2_err.is_empty());
    let a2_task_after_rollback = read(&swarm.run.join("agents/2/task.md"));
    assert!(
        a2_task_after_rollback.contains("Shared brief v1")
            && !a2_task_after_rollback.contains("Shared brief v3"),
        "failed modify rollback must restore agent 2 task.md to v1: {a2_task_after_rollback}"
    );
    std::fs::set_permissions(&inbox2, std::fs::Permissions::from_mode(0o700))
        .expect("restore inbox2 perms");

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
}

#[test]
fn modify_rejects_usage_limited_agent_and_never_relaunches_on_quiesced_credential() {
    let swarm = Swarm::new(&["echo hit-quota >&2; exit 3", "touch $ROOT/a2-ready; idle"])
        .with("minutes", json!(5.0));
    swarm.add_account("acct-a", r#"{"api_key":"sk-a"}"#);
    swarm.add_account("acct-b", r#"{"api_key":"sk-b"}"#);
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "a1", "account": "acct-a" },
            { "name": "a2", "account": "acct-b" }
        ]),
    );

    let child = swarm.spawn();
    wait_for("agent 1 quiesced and agent 2 active", || {
        swarm.root.join("a2-ready").exists()
            && swarm.run.join("control.sock").exists()
            && swarm
                .events_named("agent_quiesced")
                .iter()
                .any(|ev| ev["agent"] == 1)
    });

    for args in [
        &["1", "--message", "wake up"][..],
        &["1", "--restart"][..],
        &["1", "--model", "other-model"][..],
    ] {
        let err = swarm.refuses("modify", args);
        assert!(
            err.contains("quiesced") && err.contains("replace"),
            "modify {args:?} must refuse UsageLimited agent without recommending --restart: {err}"
        );
    }

    let a1_starts = swarm
        .events_named("agent_start")
        .iter()
        .filter(|ev| ev["agent"] == 1)
        .count();
    assert_eq!(
        a1_starts, 1,
        "quiesced agent 1 must never be relaunched by modify"
    );

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
}

#[test]
fn replace_with_new_prices_ignores_old_extreme_prices_when_switching_to_anthropic() {
    let swarm = Swarm::new(&["touch $ROOT/ready; idle"])
        .with("minutes", json!(5.0))
        .with(
            "prices",
            json!({ "input": 1.5e308, "cached_input": 0.0, "output": 0.0 }),
        );
    swarm.add_account("anthropic", r#"{"api_key":"sk-ant-test"}"#);

    let child = swarm.spawn();
    wait_for("agent 1 ready", || {
        swarm.root.join("ready").exists() && swarm.run.join("control.sock").exists()
    });

    let rep_out = swarm
        .command("replace")
        .args([
            "1",
            "--provider",
            "anthropic",
            "--model",
            "claude-sonnet-4-6",
            "--prices",
            "3,0.3,15",
        ])
        .output()
        .expect("replace onto anthropic with fresh prices");
    assert!(
        rep_out.status.success(),
        "replace with --prices must not check discarded old prices against anthropic: {}",
        String::from_utf8_lossy(&rep_out.stderr)
    );

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
}

#[test]
fn modify_restart_rejects_unwritable_inbox_before_stopping_agent_and_unstarted_leg_skips_duplicate_inline_task()
 {
    let swarm =
        Swarm::new(&["echo \"$$\" > a1_pid\ntouch ready\nidle\n"]).with("minutes", json!(5.0));
    let brief_v1 = swarm.brief("ro_v1.md", b"Initial brief v1.\n");
    let brief_v2 = swarm.brief("ro_v2.md", b"Updated brief v2.\n");
    let swarm = swarm.with(
        "agents",
        json!([{ "name": "worker", "count": 1, "brief": &brief_v1 }]),
    );

    let mut child = swarm.spawn();
    wait_for("agent 1 ready", || {
        swarm.work(1, "ready").exists() && swarm.run.join("control.sock").exists()
    });
    let pid_before = read(&swarm.work(1, "a1_pid"));
    let task_before = read(&swarm.run.join("agents/1/task.md"));
    let cfg_before = read(&swarm.run.join("config.json"));
    let inbox1 = swarm.run.join("agents/1/inbox");
    std::fs::set_permissions(&inbox1, std::fs::Permissions::from_mode(0o500))
        .expect("chmod inbox 0500");

    let mod_out = swarm
        .command("modify")
        .args([
            "1",
            "--brief",
            brief_v2.to_str().expect("brief_v2 str"),
            "--message",
            "Should fail before stopping",
            "--restart",
        ])
        .output()
        .expect("modify --restart on unwritable inbox");
    assert!(
        !mod_out.status.success(),
        "modify --restart must fail when inbox is unwritable"
    );
    assert!(
        swarm.events_named("agent_modified").is_empty(),
        "failed modify --restart must not emit agent_modified"
    );
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    assert_eq!(read(&swarm.work(1, "a1_pid")), pid_before);
    assert_eq!(read(&swarm.run.join("agents/1/task.md")), task_before);
    assert_eq!(read(&swarm.run.join("config.json")), cfg_before);

    std::fs::set_permissions(&inbox1, std::fs::Permissions::from_mode(0o700))
        .expect("restore inbox 0700");
    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let (port, seen) = spawn_concurrent_mock_model_server(|body, _idx| {
        let input = body["input"].as_array().expect("input array");
        let first_text = input[0]["content"][0]["text"].as_str().unwrap_or("");
        if first_text.contains("Fresh leg 3 with message.") {
            return (
                200,
                "text/event-stream",
                openai_sse_bash(
                    "l3_a1",
                    "mkfifo l3_g1 && touch leg3_a1_started && read _ < l3_g1",
                ),
            );
        }
        if first_text.contains("Fresh leg 3 brief only.") {
            return (
                200,
                "text/event-stream",
                openai_sse_bash(
                    "l3_a2",
                    "mkfifo l3_g2 && touch leg3_a2_started && read _ < l3_g2",
                ),
            );
        }
        if first_text.contains("Keep swarm alive.") {
            return (
                200,
                "text/event-stream",
                openai_sse_bash(
                    "keep",
                    "mkfifo keep_g && touch keeper_ready && read _ < keep_g",
                ),
            );
        }
        let has_tool = input
            .iter()
            .any(|item| item["type"] == "function_call_output");
        if !has_tool {
            (200, "text/event-stream", openai_sse_bash("work", "true"))
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_message("Done with empty leg."),
            )
        }
    });

    let base = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0));
    write_valid_openai_auth(&base);

    let b_rot = base.brief("rot.md", b"Rotate empty legs.\n");
    let b_keep = base.brief("keep.md", b"Keep swarm alive.\n");
    let b_leg3_msg = base.brief("leg3_msg.md", b"Fresh leg 3 with message.\n");
    let b_leg3_only = base.brief("leg3_only.md", b"Fresh leg 3 brief only.\n");
    let swarm2 = base.with(
        "agents",
        json!([
            { "name": "rot1", "count": 1, "brief": &b_rot },
            { "name": "rot2", "count": 1, "brief": &b_rot },
            { "name": "keeper", "count": 1, "brief": &b_keep },
        ]),
    );

    let mut child2 = swarm2.spawn();
    wait_for("agents 1 and 2 quiesced on unstarted leg 3", || {
        swarm2.work(3, "keeper_ready").exists()
            && swarm2
                .events_named("leg_reset")
                .iter()
                .filter(|ev| ev["agent"] == 1)
                .count()
                == 2
            && swarm2
                .events_named("leg_reset")
                .iter()
                .filter(|ev| ev["agent"] == 2)
                .count()
                == 2
    });

    let mod1 = swarm2
        .command("modify")
        .args([
            "1",
            "--brief",
            b_leg3_msg.to_str().expect("b_leg3_msg str"),
            "--message",
            "Fresh leg 3 note.",
        ])
        .output()
        .expect("modify unstarted leg 3 with brief and message");
    assert!(
        mod1.status.success(),
        "{}",
        String::from_utf8_lossy(&mod1.stderr)
    );

    let mod2 = swarm2
        .command("modify")
        .args([
            "2",
            "--brief",
            b_leg3_only.to_str().expect("b_leg3_only str"),
        ])
        .output()
        .expect("modify unstarted leg 3 with brief only");
    assert!(
        mod2.status.success(),
        "{}",
        String::from_utf8_lossy(&mod2.stderr)
    );

    wait_for(
        "both unstarted leg 3 agents woke and started turn 0",
        || swarm2.work(1, "leg3_a1_started").exists() && swarm2.work(2, "leg3_a2_started").exists(),
    );

    let recorded = seen.lock().expect("lock seen");
    let extract_users = |req: &Value| -> Vec<String> {
        req["input"]
            .as_array()
            .expect("input array")
            .iter()
            .filter_map(|item| {
                (item["role"] == "user")
                    .then(|| item["content"][0]["text"].as_str().map(str::to_owned))
                    .flatten()
            })
            .collect()
    };
    let a1_leg3_req = recorded
        .iter()
        .find(|req| {
            extract_users(req)
                .first()
                .is_some_and(|t| t.contains("Fresh leg 3 with message."))
        })
        .expect("agent 1 leg 3 request");
    let a1_users = extract_users(a1_leg3_req);
    assert_eq!(
        a1_users.len(),
        2,
        "unstarted leg 3 with --brief + --message must not duplicate task body: {a1_users:?}"
    );
    assert_eq!(a1_users[1], "Fresh leg 3 note.\n");

    let a2_leg3_req = recorded
        .iter()
        .find(|req| {
            extract_users(req)
                .first()
                .is_some_and(|t| t.contains("Fresh leg 3 brief only."))
        })
        .expect("agent 2 leg 3 request");
    let a2_users = extract_users(a2_leg3_req);
    assert_eq!(
        a2_users.len(),
        1,
        "unstarted leg 3 with --brief alone must wake with task.md only and no duplicate inbox: {a2_users:?}"
    );
    drop(recorded);

    let stop2 = swarm2.command("stop").output().expect("stop swarm2");
    assert!(
        stop2.status.success(),
        "{}",
        String::from_utf8_lossy(&stop2.stderr)
    );
    exited(&mut child2);
    swarm2.wait_end("interrupted");
}
