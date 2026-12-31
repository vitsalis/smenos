use super::*;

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
  if [ ! -e "$SMENOS_RUN/results" ] && [ -f "$SMENOS_BATON/answer" ]; then
    cat "$SMENOS_BATON/answer" > saw_result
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
    .with("sandbox", json!(HOST_SANDBOX))
    .with("baton", json!("observe"))
    .with("minutes", json!(2.0));

    let brief_a = swarm.brief("brief_a.md", b"Role A original.\n");
    let brief_a2 = swarm.brief("brief_a2.md", b"Role A updated in place.\n");
    let brief_b = swarm.brief("brief_b.md", b"Role B original.\n");
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "explorer", "count": 1, "brief": &brief_a },
            { "name": "builder", "count": 1, "brief": &brief_b },
        ]),
    );

    let mut child = swarm.spawn();
    wait_for("both agents ready and result 1 judged", || {
        swarm.work(1, "ready_1").exists()
            && swarm.work(2, "a2_ready").exists()
            && swarm.run.join("results/2/1.json").exists()
            && swarm.run.join("record/answer").exists()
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
    assert!(msg1.contains("Role A updated in place."), "{msg1}");
    assert!(
        msg1.contains("## Operator Message\n\nSteer without restart."),
        "{msg1}"
    );
    assert!(!msg1.contains("$SMENOS_SESSION/task.md"), "{msg1}");
    let task1 = read(&swarm.work(1, "task_1"));
    assert!(task1.contains("Role A updated in place."), "{task1}");
    assert_eq!(swarm.events_named("agent_start").len(), 2);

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
    .allow_restarts()
    .with("minutes", json!(2.0));

    let brief_path = swarm.brief("b.md", b"Valid brief.\n");
    let swarm = swarm.with(
        "agents",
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
                .contains("\n1\talpha\tmodel-under-test\tended: exit 1 after 3 restarts\t")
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

    let bad_name = swarm
        .command("modify")
        .args(["2", "--name", "-"])
        .output()
        .expect("modify reserved name");
    assert!(!bad_name.status.success());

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
        swarm.root.join("a1-revived").exists()
            && swarm
                .status()
                .contains("\n1\talpha\tmodel-under-test\trunning\t")
    });
    assert_eq!(read(&swarm.root.join("a2-pid")), a2_pid);

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");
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
touch phase2_done
idle
"#,
        r#"
echo "$$" > a2_pid
touch a2_ready
idle
"#,
    ])
    .with("sandbox", json!(HOST_SANDBOX))
    .with("baton", json!("observe"))
    .with("minutes", json!(2.0));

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
    assert!(
        swarm
            .status()
            .contains("\n2\t-\tmodel-under-test\trunning\t")
    );

    let host_inbox_dir = swarm.root.join("host_inbox_sentinel");
    std::fs::create_dir_all(&host_inbox_dir).expect("host inbox dir");
    std::fs::write(swarm.work(1, "phase2_go"), "").expect("advance phase2");
    wait_for("agent 1 replaced task.md with directory", || {
        swarm.work(1, "phase2_done").exists()
    });

    let dir_res = swarm
        .command("modify")
        .args(["1", "--message", "must not crash on directory task.md"])
        .output()
        .expect("modify on directory task.md");
    assert!(
        !dir_res.status.success(),
        "{}",
        String::from_utf8_lossy(&dir_res.stdout)
    );
    let dir_err = String::from_utf8_lossy(&dir_res.stderr);
    assert!(
        dir_err.contains("task.md") && dir_err.contains("directory"),
        "expected task.md directory rejection, got: {dir_err}"
    );
    assert_eq!(read(&swarm.work(2, "a2_pid")), a2_pid);
    assert!(
        swarm
            .status()
            .contains("\n2\t-\tmodel-under-test\trunning\t")
    );

    std::fs::remove_dir(swarm.run.join("agents/1/task.md")).expect("remove task dir");
    std::fs::remove_dir_all(swarm.run.join("agents/1/inbox")).expect("remove real inbox dir");
    std::os::unix::fs::symlink(&host_inbox_dir, swarm.run.join("agents/1/inbox"))
        .expect("symlink inbox to host dir");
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
    let inbox_err = String::from_utf8_lossy(&inbox_symlink_res.stderr);
    assert!(
        inbox_err.contains("inbox"),
        "expected inbox symlink rejection, got: {inbox_err}"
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
    let secret_sibling = base.root.join("smenos-config/accounts/openai/sibling.md");
    std::fs::write(&secret_sibling, "secret sibling\n").expect("write sibling");
    let alias_auth_dir = base.root.join("alias-auth-dir");
    std::os::unix::fs::symlink(
        base.root.join("smenos-config/accounts/openai"),
        &alias_auth_dir,
    )
    .expect("symlink alias auth dir");
    let via_symlink_dir = alias_auth_dir.join("sibling.md");

    let initial_brief = base.brief("init.md", b"initial\n");
    let swarm = base.with(
        "agents",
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
            via_symlink_dir.to_str().expect("via_symlink_dir str"),
        ])
        .output()
        .expect("modify with brief in symlinked auth dir");
    assert!(!err_symlink_auth.status.success());
    assert!(
        String::from_utf8_lossy(&err_symlink_auth.stderr).contains("credential director"),
        "{}",
        String::from_utf8_lossy(&err_symlink_auth.stderr)
    );

    let err_blank = swarm
        .command("modify")
        .args(["1", "--brief", ""])
        .output()
        .expect("modify with blank brief");
    assert!(!err_blank.status.success());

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
  python3 -c 'import os,socket; p=os.environ["SMENOS_PROXY_SOCKET"]; os.chdir(os.path.dirname(p)); s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect("./"+os.path.basename(p)); s.sendall(b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"); s.recv(4096); s.close()'
  echo "quota" >&2
  exit 3
fi
echo '{"status":"valid","score":7,"feedback":"ok"}'"#;
    let swarm = Swarm::new(&[
        r#"
if [ ! -e second_session ]; then
  touch first_ready
  idle
fi
echo ok > answer
submit answer > /dev/null
idle
"#,
        r#"
touch a2_ready
idle
"#,
    ])
    .with("minutes", json!(2.0))
    .manifest_json(json!({
        "objective": {"kind": "single-direction", "direction": "higher"},
        "judge": {
            "sandbox": "none",
            "command": judge_cmd,
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
    }))
    .enable_judge_limit();
    let brief_a = swarm.brief("a.md", b"role a\n");
    let brief_b = swarm.brief("b.md", b"role b\n");
    let swarm = swarm.with(
        "agents",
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
            "--name",
            "pivoted",
            "--brief",
            brief_b.to_str().expect("brief b"),
        ])
        .output()
        .expect("live replace name");
    assert!(
        rep.status.success(),
        "{}",
        String::from_utf8_lossy(&rep.stderr)
    );
    wait_for("replaced agent 1 ready before restart", || {
        swarm.work(1, "first_ready").exists()
    });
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
    swarm.drain_ended(&[], "drained");
    assert_eq!(
        swarm.result("1", 1),
        json!({
            "number": 1,
            "agent": 1,
            "leg": 2,
            "leg_number": 1,
            "verdict": "valid",
            "measure": 7.0,
            "feedback": "ok",
            "files": ["answer"],
        })
    );

    let persisted_cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("read persisted config");
    assert_eq!(persisted_cfg["agents"][0]["name"], json!("pivoted"));

    let mut mismatch_cfg = persisted_cfg.clone();
    mismatch_cfg["agents"][0]["name"] = json!("worker");
    std::fs::write(
        swarm.run.join("config.json"),
        serde_json::to_string_pretty(&mismatch_cfg).expect("serialize mismatch config"),
    )
    .expect("write mismatch config");
    let cont = swarm
        .command("continue")
        .output()
        .expect("continue with stale name");
    assert!(!cont.status.success());
    let stderr = String::from_utf8_lossy(&cont.stderr);
    assert!(stderr.contains("pivoted"), "{stderr}");

    let mut cfg = persisted_cfg;
    cfg["agents"] = json!([
        { "name": "pivoted", "count": 1, "brief": &brief_b },
        { "name": "worker", "count": 2, "brief": &brief_a },
    ]);
    std::fs::write(
        swarm.run.join("config.json"),
        serde_json::to_string_pretty(&cfg).expect("serialize config"),
    )
    .expect("write grown config");
    swarm.drain_ended(&[], "drained");
    let mut grown_child = swarm
        .command("continue")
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
  touch restarted_once
  touch full_line_written
  idle
else
  printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
  touch epoch2_logged
  idle
fi
"#,
    ])
    .with("context_window_tokens", json!(10_000_000))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(50.0));

    let mut child = swarm.spawn();
    wait_for("half trace line written", || {
        swarm.work(1, "half_line_written").exists() && swarm.run.join("control.sock").exists()
    });

    let long_name = "a".repeat(257);
    let err_name = swarm
        .command("modify")
        .args(["1", "--name", &long_name])
        .output()
        .expect("oversized name");
    assert!(!err_name.status.success());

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
    let mod_prices_stdout = String::from_utf8_lossy(&mod_prices.stdout);
    assert!(
        !mod_prices_stdout.contains("pass --prices to reprice")
            && !mod_prices_stdout.contains("kept prices"),
        "{mod_prices_stdout}"
    );
    wait_for("third spend recorded", || {
        swarm.status().contains("\nspend\t$12.00 / $50.00\n")
    });

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");
}

#[test]
fn optional_role_briefs_across_mixed_models_live_modify_replace_and_continue() {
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
    .with("minutes", json!(1.0))
    .with("sandbox", json!(HOST_SANDBOX));

    swarm.add_account("anthropic", r#"{"api_key":"sk-ant-api03-test"}"#);

    let live_brief = swarm.brief("live-explorer.md", b"Live attached explorer brief.\n");
    let prover_brief = swarm.brief("prover-part2.md", b"Prover brief for part 2.\n");

    let mut agents_part1 = json!([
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
            "api_base": "https://anthropic.invalid/v1",
            "account": "anthropic",
            "max_output_tokens": 4096,
            "prices": { "input": 3.0, "cached_input": 0.3, "output": 15.0 },
        },
        {
            "name": "verifier",
            "count": 1,
            "model": "gpt-verifier",
        },
    ]);
    let swarm = swarm.with("agents", agents_part1.clone());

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
    assert!(!task1.contains("## Brief"), "{task1}");
    assert!(!task2.contains("## Brief"), "{task2}");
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
    let mod_notice = read(&swarm.work(1, "modified_notice"));
    assert!(
        mod_notice.contains("Live attached explorer brief.")
            && !mod_notice.contains("$SMENOS_SESSION/task.md"),
        "{mod_notice}"
    );
    let task1_modified = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task1_modified.contains("\n## Brief\n\nLive attached explorer brief.\n"),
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
    assert!(!task3_replaced.contains("## Brief"), "{task3_replaced}");

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");

    agents_part1[1]["brief"] = json!(&prover_brief);
    let swarm = swarm.with("agents", agents_part1);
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

    let part2_inbox_1 = read(&swarm.work(1, "inbox_part2_body"));
    assert!(
        part2_inbox_1.contains("The run continues.")
            && part2_inbox_1.contains("Find the smallest number.")
            && !part2_inbox_1.contains("## Brief")
            && !part2_inbox_1.contains("$SMENOS_SESSION/task.md"),
        "{part2_inbox_1}"
    );
    let part2_inbox_2 = read(&swarm.work(2, "inbox_part2_body"));
    assert!(
        part2_inbox_2.contains("The run continues.")
            && part2_inbox_2.contains("Prover brief for part 2.")
            && !part2_inbox_2.contains("$SMENOS_SESSION/task.md"),
        "{part2_inbox_2}"
    );
    assert_eq!(
        read(&swarm.work(3, "inbox_part2_body")),
        "The run continues.\n"
    );

    swarm.drain_ended(&[], "drained");

    swarm.replace(1);
    swarm.continued("agents_finished");
    let task1_p4 = read(&swarm.run.join("agents/1/task.md"));
    assert!(!task1_p4.contains("## Brief"), "{task1_p4}");
}

fn user_texts(req: &Value) -> Vec<String> {
    req["input"]
        .as_array()
        .expect("request input array")
        .iter()
        .filter_map(|item| {
            (item["role"] == "user")
                .then(|| item["content"][0]["text"].as_str().map(str::to_owned))
                .flatten()
        })
        .collect()
}

#[test]
fn live_modify_brief_delivers_inline_to_builtin_agent_and_persists_across_restart_leg_reset_and_continue()
 {
    let (port, seen) = spawn_mock_model_server(|body, call_idx| match call_idx {
        0 => (
            200,
            "text/event-stream",
            openai_sse_bash("c1", "mkfifo gate1 && touch turn1_ready && read _ < gate1"),
        ),
        1 => (
            200,
            "text/event-stream",
            openai_sse_bash("c2", "mkfifo gate2 && touch turn2_ready && read _ < gate2"),
        ),
        2 => (
            200,
            "text/event-stream",
            openai_sse_bash("c3", "mkfifo gate3 && touch turn3_ready && read _ < gate3"),
        ),
        3 => (
            200,
            "text/event-stream",
            openai_sse_bash("c4", "mkfifo gate4 && touch turn4_ready && read _ < gate4"),
        ),
        4 => (
            200,
            "text/event-stream",
            openai_sse_bash_with_usage(
                "c5",
                "mkfifo gate5 && touch turn5_ready && read _ < gate5",
                60_000,
                10_000,
            ),
        ),
        5 => (
            200,
            "text/event-stream",
            openai_sse_bash("c6", "mkfifo gate6 && touch leg2_ready && read _ < gate6"),
        ),
        6 => (
            200,
            "text/event-stream",
            openai_sse_bash("c7", "mkfifo gate7 && touch part2_ready && read _ < gate7"),
        ),
        _ => {
            let summary = format!(
                "seen_items={}",
                body["input"].as_array().map_or(0, Vec::len)
            );
            (200, "text/event-stream", openai_sse_message(&summary))
        }
    });

    let base = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0))
        .with("leg_dollars", json!(5.0))
        .with(
            "prices",
            json!({ "input": 100.0, "cached_input": 0.0, "output": 100.0 }),
        );
    write_valid_openai_auth(&base);

    let brief_v1 = base.brief("wave8_v1.md", b"Original Wave-8 brief v1.\n");
    let brief_v2 = base.brief("wave8_v2.md", b"Live inline brief v2.\n");
    let brief_v3 = base.brief("wave8_v3.md", b"Restarted active-leg brief v3.\n");
    let brief_v4 = base.brief(
        "wave8_v4.md",
        b"Persistent brief v4 across reset and continue.\n",
    );
    let swarm = base.with(
        "agents",
        json!([{ "name": "researcher", "count": 1, "brief": &brief_v1 }]),
    );

    let mut child = swarm.spawn();
    wait_for("turn 1 ready", || {
        swarm.work(1, "turn1_ready").exists() && swarm.run.join("control.sock").exists()
    });
    let req0_users = user_texts(&seen.lock().expect("lock seen")[0]);
    assert_eq!(req0_users.len(), 1);
    assert!(req0_users[0].contains("Original Wave-8 brief v1."));

    let mod_live = swarm
        .command("modify")
        .args([
            "1",
            "--brief",
            brief_v2.to_str().expect("brief_v2 str"),
            "--message",
            "Pivot immediately.",
        ])
        .output()
        .expect("live modify --brief --message");
    assert!(
        mod_live.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_live.stderr)
    );
    std::fs::write(swarm.work(1, "gate1"), "go\n").expect("release gate1");
    wait_for("turn 2 ready after live modify", || {
        swarm.work(1, "turn2_ready").exists() && seen.lock().expect("lock seen").len() >= 2
    });
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    let req1_users = user_texts(&seen.lock().expect("lock seen")[1]);
    let live_notice = req1_users.last().expect("live modify user message");
    assert!(
        live_notice.contains("Live inline brief v2."),
        "live modify must inline new brief text: {live_notice}"
    );
    assert!(
        live_notice.contains("## Operator Message\n\nPivot immediately."),
        "live modify must delimit operator message: {live_notice}"
    );
    assert!(
        !live_notice.contains("$SMENOS_SESSION/task.md"),
        "live modify must not instruct worker to read $SMENOS_SESSION/task.md: {live_notice}"
    );

    let mod_restart = swarm
        .command("modify")
        .args([
            "1",
            "--brief",
            brief_v3.to_str().expect("brief_v3 str"),
            "--message",
            "Restart pivot.",
            "--restart",
        ])
        .output()
        .expect("modify --brief --restart");
    assert!(
        mod_restart.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_restart.stderr)
    );
    wait_for("turn 3 ready after --restart", || {
        swarm.work(1, "turn3_ready").exists() && seen.lock().expect("lock seen").len() >= 3
    });
    assert_eq!(swarm.events_named("agent_start").len(), 2);
    assert!(swarm.events_named("leg_reset").is_empty());
    let req2_users = user_texts(&seen.lock().expect("lock seen")[2]);
    let restart_notice = req2_users.last().expect("restart modify user message");
    assert!(
        restart_notice.contains("Restarted active-leg brief v3."),
        "restart modify on active leg must inline new brief text: {restart_notice}"
    );
    assert!(
        restart_notice.contains("## Operator Message\n\nRestart pivot."),
        "restart modify must delimit operator message: {restart_notice}"
    );
    assert!(
        !restart_notice.contains("$SMENOS_SESSION/task.md"),
        "restart modify must not reference $SMENOS_SESSION/task.md: {restart_notice}"
    );

    let mod_clear = swarm
        .command("modify")
        .args(["1", "--no-brief", "--message", "Back to baseline."])
        .output()
        .expect("modify --no-brief");
    assert!(
        mod_clear.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_clear.stderr)
    );
    std::fs::write(swarm.work(1, "gate3"), "go\n").expect("release gate3");
    wait_for("turn 4 ready after --no-brief", || {
        swarm.work(1, "turn4_ready").exists() && seen.lock().expect("lock seen").len() >= 4
    });
    let req3_users = user_texts(&seen.lock().expect("lock seen")[3]);
    let clear_notice = req3_users.last().expect("no-brief user message");
    assert!(
        clear_notice.contains("cleared") && clear_notice.contains("Find the smallest number."),
        "no-brief must deliver cleared/reverted task inline: {clear_notice}"
    );
    assert!(
        !clear_notice.contains("## Brief")
            && !clear_notice.contains("Restarted active-leg brief v3."),
        "no-brief notice must omit cleared brief: {clear_notice}"
    );
    assert!(
        clear_notice.contains("## Operator Message\n\nBack to baseline."),
        "no-brief must delimit operator message: {clear_notice}"
    );
    assert!(
        !clear_notice.contains("$SMENOS_SESSION/task.md"),
        "no-brief must not reference $SMENOS_SESSION/task.md: {clear_notice}"
    );

    let mod_persist = swarm
        .command("modify")
        .args(["1", "--brief", brief_v4.to_str().expect("brief_v4 str")])
        .output()
        .expect("modify --brief v4");
    assert!(
        mod_persist.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_persist.stderr)
    );
    std::fs::write(swarm.work(1, "gate4"), "go\n").expect("release gate4");
    wait_for("leg 2 started after leg_budget reset", || {
        swarm.work(1, "leg2_ready").exists() && seen.lock().expect("lock seen").len() >= 6
    });
    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0]["leg"], json!(2));
    assert_eq!(resets[0]["reason"], json!("leg_budget"));

    let req5_users = user_texts(&seen.lock().expect("lock seen")[5]);
    assert_eq!(req5_users.len(), 1);
    assert!(
        req5_users[0].contains("Persistent brief v4 across reset and continue."),
        "leg 2 fresh task must preserve modified brief v4: {}",
        req5_users[0]
    );

    let stop_out = swarm.command("stop").output().expect("stop part 1");
    assert!(
        stop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    exited(&mut child);
    swarm.wait_end("interrupted");

    let persisted_cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("persisted config.json");
    assert!(
        persisted_cfg["agents"][0]["brief"]
            .as_str()
            .is_some_and(|path| path.ends_with("wave8_v4.md")),
        "config.json must persist brief_v4 path: {persisted_cfg}"
    );

    let mut cont1 = swarm
        .command("continue")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("continue part 2");
    wait_for("part 2 ready with persisted brief v4", || {
        swarm.work(1, "part2_ready").exists() && seen.lock().expect("lock seen").len() >= 7
    });
    let req6_users = user_texts(&seen.lock().expect("lock seen")[6]);
    assert_eq!(
        req6_users.last().expect("part 2 continue notice"),
        "The run continues.\n"
    );
    assert!(
        read(&swarm.run.join("agents/1/task.md"))
            .contains("Persistent brief v4 across reset and continue.")
    );

    let stop2 = swarm.command("stop").output().expect("stop part 2");
    assert!(
        stop2.status.success(),
        "{}",
        String::from_utf8_lossy(&stop2.stderr)
    );
    exited(&mut cont1);
    wait_for("part 2 ended", || swarm.events_named("end").len() == 2);

    std::fs::write(&brief_v4, "Updated brief v5 on continue.\n").expect("edit brief v4 to v5");
    let mut cont2 = swarm
        .command("continue")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("continue part 3 with edited brief");
    wait_for("part 3 model call received edited brief inline", || {
        seen.lock().expect("lock seen").len() >= 8
    });
    let req7_users = user_texts(&seen.lock().expect("lock seen")[7]);
    let cont_notice = req7_users.last().expect("part 3 task-changed notice");
    assert!(
        cont_notice.contains("The run continues.")
            && cont_notice.contains("Updated brief v5 on continue."),
        "continue must inline updated task instructions: {cont_notice}"
    );
    assert!(
        !cont_notice.contains("$SMENOS_SESSION/task.md"),
        "continue must not reference $SMENOS_SESSION/task.md: {cont_notice}"
    );

    let _ = swarm.command("stop").output();
    exited(&mut cont2);
    wait_for("part 3 ended", || swarm.events_named("end").len() == 3);
}

#[test]
fn live_modify_brief_in_waiting_cap_reset_and_oversized_notice_rejection() {
    let (port, seen) = spawn_mock_model_server(|_, call_idx| match call_idx {
        0 => (
            200,
            "text/event-stream",
            openai_sse_bash(
                "cap1",
                "echo 'hold cap1 10' > answer && submit answer > /dev/null && touch sub_sent",
            ),
        ),
        1 => (
            200,
            "text/event-stream",
            openai_sse_bash_with_usage(
                "cap2",
                "mkfifo cap_gate && touch cap_turn2 && read _ < cap_gate",
                60_000,
                10_000,
            ),
        ),
        _ => (
            200,
            "text/event-stream",
            openai_sse_bash(
                "cap3",
                "mkfifo leg2_gate && touch leg2_cap_ready && read _ < leg2_gate",
            ),
        ),
    });

    let base = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0))
        .with("leg_dollars", json!(5.0))
        .with(
            "prices",
            json!({ "input": 100.0, "cached_input": 0.0, "output": 100.0 }),
        );
    write_valid_openai_auth(&base);

    let brief_initial = base.brief("cap_init.md", b"Initial cap brief.\n");
    let brief_next = base.brief("cap_next.md", b"WaitingCapReset brief text.\n");
    let swarm = base.with(
        "agents",
        json!([{ "name": "worker", "count": 1, "brief": &brief_initial }]),
    );

    let mut child = swarm.spawn();
    wait_for("agent 1 entered WaitingCapReset", || {
        swarm.package.join("started-cap1").exists()
            && !swarm.events_named("agent_waiting_cap").is_empty()
    });

    let mod_cap = swarm
        .command("modify")
        .args([
            "1",
            "--brief",
            brief_next.to_str().expect("brief_next str"),
            "--message",
            "Carry into leg 2.",
            "--restart",
        ])
        .output()
        .expect("modify --brief --message --restart during WaitingCapReset");
    assert!(
        mod_cap.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_cap.stderr)
    );
    assert!(swarm.events_named("leg_reset").is_empty());

    let mod_cap_msg = swarm
        .command("modify")
        .args(["1", "--message", "Second cap note."])
        .output()
        .expect("modify --message during WaitingCapReset");
    assert!(
        mod_cap_msg.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_cap_msg.stderr)
    );

    std::fs::write(swarm.package.join("open-cap1"), "").expect("release judge cap1");
    wait_for("leg 2 started after WaitingCapReset resolved", || {
        swarm.work(1, "leg2_cap_ready").exists() && seen.lock().expect("lock seen").len() >= 3
    });
    let leg2_users = user_texts(&seen.lock().expect("lock seen")[2]);
    assert_eq!(leg2_users.len(), 2, "{leg2_users:?}");
    assert!(
        leg2_users[0].contains("WaitingCapReset brief text."),
        "leg 2 task must contain updated brief: {}",
        leg2_users[0]
    );
    assert_eq!(leg2_users[1], "Carry into leg 2.\nSecond cap note.\n");

    let stop_out = swarm.command("stop").output().expect("stop cap swarm");
    assert!(
        stop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    exited(&mut child);
    swarm.wait_end("interrupted");

    let oversize_swarm = Swarm::new(&["touch ready\nidle\n"]).with("minutes", json!(5.0));
    let mut big_pkg_brief = String::from("Base package problem.\n");
    big_pkg_brief.push_str(&"p".repeat(3_500_000));
    big_pkg_brief.push('\n');
    std::fs::write(oversize_swarm.package.join("brief.md"), &big_pkg_brief)
        .expect("write 3.5MiB package brief");
    let big_slot_brief = oversize_swarm.brief(
        "big_slot.md",
        format!("{}\n", "b".repeat(900_000)).as_bytes(),
    );
    let mut oversize_child = oversize_swarm.spawn();
    wait_for("oversize swarm ready", || {
        oversize_swarm.work(1, "ready").exists() && oversize_swarm.run.join("control.sock").exists()
    });
    let task_before = read(&oversize_swarm.run.join("agents/1/task.md"));
    let cfg_before = read(&oversize_swarm.run.join("config.json"));
    let edge_fill_len = (agent::SESSION_FILE_BYTES_MAX as usize)
        .saturating_sub(task_before.len())
        .saturating_sub(32);
    assert!(
        edge_fill_len > 0 && (edge_fill_len as u64) < 1_048_576,
        "edge brief size {edge_fill_len} must be within live brief cap"
    );
    let edge_slot_brief = oversize_swarm.brief(
        "edge_slot.md",
        format!("{}\n", "e".repeat(edge_fill_len)).as_bytes(),
    );

    for brief_path in [&big_slot_brief, &edge_slot_brief] {
        for extra_args in [&[][..], &["--restart"][..]] {
            let mut args = vec!["1", "--brief", brief_path.to_str().expect("brief path str")];
            args.extend_from_slice(extra_args);
            let out = oversize_swarm
                .command("modify")
                .args(&args)
                .output()
                .expect("modify oversized combined task");
            assert!(
                !out.status.success(),
                "expected oversized task notice rejection for {args:?}"
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("4194304") || stderr.contains("session file limit"),
                "expected typed session limit error, got: {stderr}"
            );
            assert_eq!(
                read(&oversize_swarm.run.join("agents/1/task.md")),
                task_before
            );
            assert_eq!(read(&oversize_swarm.run.join("config.json")), cfg_before);
            assert!(inbox_names(&oversize_swarm, 1).is_empty());
        }
    }

    signal(&oversize_child, "INT");
    exited(&mut oversize_child);
    oversize_swarm.wait_end("interrupted");
}
