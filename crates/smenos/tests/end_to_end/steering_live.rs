use super::*;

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
    .with("context_window_tokens", json!(10_000_000))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(4.0));

    let shared_brief = swarm.brief("shared.md", b"Initial shared role brief.\n");
    let new_brief = swarm.brief("pivoted.md", b"Fresh pivoted role brief.\n");
    let swarm = swarm.with(
        "agents",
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
            "--name",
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
    assert!(stdout.contains("name pivoted"), "{stdout}");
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
        status_live.contains("\n1\tpivoted\tgpt-live-new\trunning\t2\t$2.50\t"),
        "{status_live}"
    );
    assert!(
        status_live.contains("\n2\tworker\tmodel-under-test\trunning\t1\t$0.00\t"),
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

    let persisted: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("persisted config");
    assert_eq!(persisted["agents"][0]["name"], json!("pivoted"));
    assert_eq!(persisted["agents"][0]["model"], json!("gpt-live-new"));
    assert_eq!(persisted["agents"][1]["name"], json!("worker"));

    let mut mismatched = persisted.clone();
    mismatched["agents"][0]["name"] = json!("worker");
    std::fs::write(
        swarm.run.join("config.json"),
        serde_json::to_string_pretty(&mismatched).expect("serialize mismatched"),
    )
    .expect("write mismatched config");
    let continue_reject = swarm
        .command("continue")
        .output()
        .expect("continue with mismatched name");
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

    let bad_role = swarm
        .command("modify")
        .args(["2", "--role", "gamma"])
        .output()
        .expect("modify removed --role flag");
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

    let auth_path = swarm.root.join("smenos-config/accounts/openai/auth.json");
    let bad_auth_brief = swarm
        .command("modify")
        .args(["2", "--brief", auth_path.to_str().expect("auth path")])
        .output()
        .expect("brief overlapping account auth");
    assert!(!bad_auth_brief.status.success());
    assert!(
        String::from_utf8_lossy(&bad_auth_brief.stderr).contains("credential director"),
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
        swarm.root.join("a1-revived").exists()
            && swarm
                .status()
                .contains("\n1\talpha\tmodel-under-test\trunning\t")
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
    assert!(
        swarm
            .status()
            .contains("\n2\t-\tmodel-under-test\trunning\t")
    );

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
    assert!(
        swarm
            .status()
            .contains("\n2\t-\tmodel-under-test\trunning\t")
    );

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
    let secret_sibling = base.root.join("smenos-config/accounts/openai/sibling.md");
    std::fs::write(&secret_sibling, "secret sibling\n").expect("write sibling");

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
            secret_sibling.to_str().expect("sibling str"),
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
        "sandbox": "none",
        "command": judge_cmd,
        "objective": {"kind": "single-direction", "direction": "higher"},
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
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
        .expect("drain after live name");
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
    let drain_grown = swarm
        .command("drain")
        .output()
        .expect("drain after growing agents in config");
    assert!(
        drain_grown.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_grown.stderr)
    );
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

    let norole = Swarm::new(&["exit 1"]).with("minutes", json!(2.0));
    norole.ended_failed("agents_ended");
    let norole_brief = norole.brief("added.md", b"added role\n");
    let mut norole_cfg: Value =
        serde_json::from_str(&read(&norole.run.join("config.json"))).expect("norole cfg");
    norole_cfg["agents"] = json!([{ "name": "added", "count": 1, "brief": &norole_brief }]);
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
        .expect("continue after norole drain with added name");
    assert!(!norole_cont.status.success());
    let norole_err = String::from_utf8_lossy(&norole_cont.stderr);
    assert!(norole_err.contains("without a name"), "{norole_err}");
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
    .with("minutes", json!(1.0))
    .with("sandbox", json!("bwrap"));

    swarm.add_account("anthropic", r#"{"api_key":"sk-ant-api03-test"}"#);

    let live_brief = swarm.brief("live-explorer.md", b"Live attached explorer brief.\n");
    let prover_brief = swarm.brief("prover-part2.md", b"Prover brief for part 2.\n");

    let agents_part1 = json!([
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
    let swarm = swarm.with("agents", agents_part1);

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

    assert!(!swarm.run.join("parts").exists());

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

    let swarm = swarm.with("minutes", json!(1.0)).with(
        "agents",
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

    assert!(!swarm.run.join("parts").exists());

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
    assert!(!swarm.run.join("parts").exists());

    swarm.replace(1);
    swarm.continued("agents_finished");
    let task1_p4 = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        !task1_p4.contains("You are agent") && !task1_p4.contains("## Brief"),
        "{task1_p4}"
    );
}
