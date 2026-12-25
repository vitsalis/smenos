use super::*;

#[test]
fn swarm_replace_live_and_offline_purges_session_readonly_files_without_replaced_dir_and_freezes_spend()
 {
    let swarm = Swarm::new(&[
        r#"
if [ ! -e "$PACKAGE/part1-live-replaced" ]; then
  echo "readonly-v1" > readonly.txt
  chmod 0400 readonly.txt
  mkdir -p ro_dir/nested
  echo "locked-v1" > ro_dir/nested/locked.txt
  chmod 0400 ro_dir/nested/locked.txt
  chmod 0500 ro_dir/nested ro_dir
  echo 12 > answer
  n=$(submit answer)
  until results | grep -q "^$n	"; do sleep 0.02; done
  echo '{"trace":"session-1"}'
  printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":500000,"output_tokens":250000}\n' "$(date +%s)" >> "$session/journal.jsonl"
  touch a1-session1-ready
  idle
elif [ ! -e "$PACKAGE/part2-after-offline-replace" ]; then
  if [ -e readonly.txt ] || [ -e ro_dir ]; then
    echo "LEAKED-V1" > leaked
    exit 9
  fi
  cat "$session"/inbox/*.md > a1-live-inbox 2>/dev/null || true
  echo "readonly-v2" > readonly_v2.txt
  chmod 0400 readonly_v2.txt
  mkdir -p ro_dir_v2/sub
  echo "locked-v2" > ro_dir_v2/sub/file.txt
  chmod 0400 ro_dir_v2/sub/file.txt
  chmod 0000 ro_dir_v2/sub ro_dir_v2
  echo '{"trace":"session-2"}'
  printf '{"event":"model","at":%s,"input_tokens":500000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
  touch a1-session2-ready
  idle
else
  if [ -e readonly.txt ] || [ -e readonly_v2.txt ] || [ -e ro_dir ] || [ -e ro_dir_v2 ]; then
    echo "LEAKED-V2" > leaked
    exit 9
  fi
  echo '{"trace":"session-3"}'
  printf '{"event":"model","at":%s,"input_tokens":100000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
  exit 1
fi
"#,
        r#"
if [ -e "$PACKAGE/part2-after-offline-replace" ]; then
  exit 1
fi
touch a2-ready
idle
"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with("model", json!("model-v1"))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(50.0))
    .with(
        "prices",
        json!({"input": 2.0, "cached_input": 0.5, "output": 4.0}),
    );

    let mut child = swarm.spawn();
    wait_for("agent 1 session 1 and agent 2 ready", || {
        swarm.work(1, "a1-session1-ready").exists()
            && swarm.work(2, "a2-ready").exists()
            && swarm.run.join("control.sock").exists()
    });
    std::fs::write(swarm.package.join("part1-live-replaced"), "").expect("mark live replaced");

    let live_out = swarm
        .command("replace")
        .args([
            "1",
            "--model",
            "model-v2",
            "--prices",
            "10,5,20",
            "--message",
            "fresh live session",
        ])
        .output()
        .expect("run live replace");
    assert!(
        live_out.status.success(),
        "{}",
        String::from_utf8_lossy(&live_out.stderr)
    );
    let live_stdout = String::from_utf8_lossy(&live_out.stdout);
    assert!(
        live_stdout.contains("replaced agent 1 live") && !live_stdout.contains("replaced/"),
        "{live_stdout}"
    );

    wait_for("agent 1 session 2 ready", || {
        swarm.work(1, "a1-session2-ready").exists()
    });
    assert!(!swarm.work(1, "leaked").exists());
    assert!(
        !swarm.run.join("replaced").exists(),
        "live replace must not create replaced/ directory"
    );
    assert!(
        read(&swarm.work(1, "a1-live-inbox")).contains("fresh live session"),
        "{}",
        read(&swarm.work(1, "a1-live-inbox"))
    );
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(read(&swarm.run.join("results/1/1/answer")), "12\n");
    let trace_after_live = read(&swarm.run.join("traces/1.jsonl"));
    assert!(
        trace_after_live.contains(r#"{"trace":"session-1"}"#)
            && trace_after_live.contains(r#"{"trace":"session-2"}"#),
        "{trace_after_live}"
    );

    let replaced_after_live = swarm.events_named("agent_replaced");
    assert_eq!(replaced_after_live.len(), 1);
    assert_eq!(replaced_after_live[0]["agent"], 1);
    assert_eq!(replaced_after_live[0]["live"], true);
    assert!(
        replaced_after_live[0].get("session").is_none(),
        "agent_replaced must omit session field: {}",
        replaced_after_live[0]
    );
    assert_eq!(replaced_after_live[0]["model"], "model-v1");
    assert_eq!(
        replaced_after_live[0]["prices"],
        json!({"input": 2.0, "cached_input": 0.5, "output": 4.0})
    );
    assert_eq!(replaced_after_live[0]["input_tokens"], 1_000_000);
    assert_eq!(replaced_after_live[0]["cached_input_tokens"], 500_000);
    assert_eq!(replaced_after_live[0]["output_tokens"], 250_000);
    assert_eq!(replaced_after_live[0]["dollars"], 2.25);

    wait_for("live status reflects frozen + live session spend", || {
        swarm.status().contains("\nspend\t$7.25 / $50.00\n")
    });

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let swarm = swarm.with("model", json!("model-v3")).with(
        "prices",
        json!({"input": 100.0, "cached_input": 50.0, "output": 200.0}),
    );
    swarm.config_write();

    let offline_stdout = swarm.replace(1);
    assert!(
        !offline_stdout.contains("replaced/"),
        "offline replace output must not reference replaced/: {offline_stdout}"
    );
    assert!(
        !swarm.run.join("agents/1").exists(),
        "offline replace must completely delete agents/1 in place"
    );
    assert!(
        !swarm.run.join("replaced").exists(),
        "offline replace must never create replaced/ directory"
    );
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(read(&swarm.run.join("results/1/1/answer")), "12\n");
    assert!(swarm.run.join("traces/1.jsonl").is_file());

    let replaced_events = swarm.events_named("agent_replaced");
    assert_eq!(replaced_events.len(), 2);
    assert!(
        replaced_events[1].get("session").is_none(),
        "offline agent_replaced must omit session field: {}",
        replaced_events[1]
    );
    assert_eq!(replaced_events[1]["model"], "model-v2");
    assert_eq!(
        replaced_events[1]["prices"],
        json!({"input": 10.0, "cached_input": 5.0, "output": 20.0})
    );
    assert_eq!(replaced_events[1]["input_tokens"], 500_000);
    assert_eq!(replaced_events[1]["dollars"], 5.0);

    let status_after_offline = swarm.status();
    assert!(
        status_after_offline.contains("\nspend\t$7.25 / $50.00\n"),
        "{status_after_offline}"
    );

    std::fs::write(swarm.package.join("part2-after-offline-replace"), "").expect("mark part 2");
    swarm.continued("agents_ended");
    assert!(!swarm.work(1, "leaked").exists());
    assert!(!swarm.run.join("replaced").exists());
    assert_eq!(swarm.last_end()["spend_dollars"], 17.25);
    let status_after_continue = swarm.status();
    assert!(
        status_after_continue.contains("\nspend\t$17.25 / $50.00\n"),
        "{status_after_continue}"
    );
    let trace_final = read(&swarm.run.join("traces/1.jsonl"));
    assert!(
        trace_final.contains(r#"{"trace":"session-1"}"#)
            && trace_final.contains(r#"{"trace":"session-2"}"#)
            && trace_final.contains(r#"{"trace":"session-3"}"#),
        "{trace_final}"
    );

    let valid_journal = read(&swarm.run.join("journal.jsonl"));
    std::fs::write(
        swarm.run.join("journal.jsonl"),
        format!(
            "{}\n",
            json!({
                "event": "start",
                "at": 1000,
                "agents": 2,
                "isolated": false,
                "sandbox": "bwrap",
            })
        ),
    )
    .expect("write start without agent_epochs");
    let missing_epochs_err = swarm.refuses("status", &[]);
    assert!(
        missing_epochs_err.contains("agent_epochs"),
        "expected start without agent_epochs to be rejected, got: {missing_epochs_err}"
    );

    std::fs::write(
        swarm.run.join("journal.jsonl"),
        format!(
            "{valid_journal}{}\n",
            json!({
                "event": "agent_replaced",
                "at": 9999999999_u64,
                "agent": 1,
            })
        ),
    )
    .expect("write agent_replaced without dollars");
    let missing_dollars_err = swarm.refuses("status", &[]);
    assert!(
        missing_dollars_err.contains("dollars"),
        "expected agent_replaced without dollars to be rejected, got: {missing_dollars_err}"
    );
    std::fs::write(swarm.run.join("journal.jsonl"), valid_journal).expect("restore journal");
}

#[test]
fn swarm_live_modify_and_replace_no_brief_clears_role_brief_and_rejects_conflicts() {
    let usage_out = swarm_command().output().expect("run swarm usage");
    assert_eq!(usage_out.status.code(), Some(2));
    let usage_err = String::from_utf8_lossy(&usage_out.stderr);
    assert!(
        usage_err
            .contains("smenos replace <run> <agent> [--name <name>] [--brief <file> | --no-brief]"),
        "{usage_err}"
    );
    assert!(
        usage_err
            .contains("smenos modify <run> <agent> [--name <name>] [--brief <file> | --no-brief]"),
        "{usage_err}"
    );

    let norole = Swarm::new(&["touch ready\nidle\n"]).with("minutes", json!(2.0));
    let mut norole_child = norole.spawn();
    wait_for("norole agent ready", || {
        norole.work(1, "ready").exists() && norole.run.join("control.sock").exists()
    });
    let norole_mod = norole
        .command("modify")
        .args(["1", "--no-brief"])
        .output()
        .expect("modify --no-brief on homogeneous run");
    assert!(
        norole_mod.status.success(),
        "{}",
        String::from_utf8_lossy(&norole_mod.stderr)
    );
    assert!(
        String::from_utf8_lossy(&norole_mod.stdout).contains("task_changed false"),
        "{}",
        String::from_utf8_lossy(&norole_mod.stdout)
    );
    let norole_rep = norole
        .command("replace")
        .args(["1", "--no-brief"])
        .output()
        .expect("replace --no-brief on homogeneous run");
    assert!(
        norole_rep.status.success(),
        "{}",
        String::from_utf8_lossy(&norole_rep.stderr)
    );
    signal(&norole_child, "INT");
    exited(&mut norole_child);
    norole.wait_end("interrupted");

    let swarm = Swarm::new(&[
        r#"
echo "keep-session" > sentinel
touch ready
await sh -c 'ls "$1/inbox"/*-modified.md >/dev/null 2>&1' _ "$session"
cat "$session/inbox"/*-modified.md > modified_notice
rm -f "$session/inbox"/*-modified.md
touch saw_modified
idle
"#,
        r#"
cp "$session/task.md" seen_task
if grep -q "Replaced brief-less" "$session"/inbox/*.md 2>/dev/null; then
  touch replaced_ready
else
  touch ready_1
fi
idle
"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with("minutes", json!(2.0));

    let initial_brief = swarm.brief("initial.md", b"Initial falsifier brief.\n");
    let alt_brief = swarm.brief("alt.md", b"Alternate brief.\n");
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "breaker", "count": 2, "brief": &initial_brief },
        ]),
    );

    for subcmd in ["modify", "replace"] {
        let both_1 = swarm
            .command(subcmd)
            .args([
                "1",
                "--brief",
                alt_brief.to_str().expect("alt_brief"),
                "--no-brief",
            ])
            .output()
            .expect("brief then no-brief");
        assert!(!both_1.status.success());
        let err_1 = String::from_utf8_lossy(&both_1.stderr);
        assert!(
            err_1.contains("cannot combine --brief and --no-brief"),
            "subcmd={subcmd} err={err_1}"
        );

        let both_2 = swarm
            .command(subcmd)
            .args([
                "1",
                "--no-brief",
                "--brief",
                alt_brief.to_str().expect("alt_brief"),
            ])
            .output()
            .expect("no-brief then brief");
        assert!(!both_2.status.success());
        let err_2 = String::from_utf8_lossy(&both_2.stderr);
        assert!(
            err_2.contains("cannot combine --brief and --no-brief"),
            "subcmd={subcmd} err={err_2}"
        );

        let dup = swarm
            .command(subcmd)
            .args(["1", "--no-brief", "--no-brief"])
            .output()
            .expect("duplicate no-brief");
        assert!(!dup.status.success());
        assert!(
            String::from_utf8_lossy(&dup.stderr).contains("--no-brief was given more than once"),
            "{}",
            String::from_utf8_lossy(&dup.stderr)
        );

        let inline_val = swarm
            .command(subcmd)
            .args(["1", "--no-brief=true"])
            .output()
            .expect("inline value on no-brief");
        assert!(!inline_val.status.success());
        assert!(
            String::from_utf8_lossy(&inline_val.stderr)
                .contains("--no-brief does not take a value"),
            "{}",
            String::from_utf8_lossy(&inline_val.stderr)
        );
    }

    let mut child = swarm.spawn();
    let sock = swarm.run.join("control.sock");
    wait_for("both role agents ready", || {
        swarm.work(1, "ready").exists() && swarm.work(2, "ready_1").exists() && sock.exists()
    });

    assert!(
        read(&swarm.run.join("agents/1/task.md"))
            .contains("\n## Brief\n\nInitial falsifier brief.\n")
    );
    assert!(
        read(&swarm.run.join("agents/2/task.md"))
            .contains("\n## Brief\n\nInitial falsifier brief.\n")
    );

    for cmd_name in ["modify", "replace"] {
        let payload = format!(
            "{{\"command\":\"{cmd_name}\",\"agent\":1,\"brief\":{},\"no_brief\":true}}\n",
            serde_json::to_string(&alt_brief).expect("json brief path")
        );
        let reply = control_roundtrip(&sock, payload.as_bytes());
        assert_eq!(reply["status"], json!("error"), "{reply}");
        assert!(
            reply["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("cannot combine --brief and --no-brief")),
            "{reply}"
        );
    }

    let mod_clear = swarm
        .command("modify")
        .args(["1", "--no-brief"])
        .output()
        .expect("modify agent 1 --no-brief");
    assert!(
        mod_clear.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_clear.stderr)
    );
    let mod_stdout = String::from_utf8_lossy(&mod_clear.stdout);
    assert!(mod_stdout.contains("updated in place"), "{mod_stdout}");
    assert!(mod_stdout.contains("task_changed true"), "{mod_stdout}");

    wait_for("agent 1 observed task_changed notice", || {
        swarm.work(1, "saw_modified").exists()
    });
    assert_eq!(read(&swarm.work(1, "sentinel")), "keep-session\n");
    assert!(
        read(&swarm.work(1, "modified_notice")).contains("$SMENOS_SESSION/task.md changed"),
        "{}",
        read(&swarm.work(1, "modified_notice"))
    );
    let task1_cleared = read(&swarm.run.join("agents/1/task.md"));
    assert!(!task1_cleared.contains("## Brief"), "{task1_cleared}");
    assert!(
        !task1_cleared.contains("Initial falsifier brief."),
        "{task1_cleared}"
    );

    let mod_again = swarm
        .command("modify")
        .args(["1", "--no-brief"])
        .output()
        .expect("modify agent 1 --no-brief idempotent");
    assert!(
        mod_again.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_again.stderr)
    );
    let mod_again_stdout = String::from_utf8_lossy(&mod_again.stdout);
    assert!(
        mod_again_stdout.contains("task_changed false"),
        "{mod_again_stdout}"
    );

    let modified_events = swarm.events_named("agent_modified");
    assert_eq!(modified_events.len(), 2);
    assert_eq!(modified_events[0]["task_changed"], json!(true));
    assert_eq!(modified_events[0]["restarted"], json!(false));
    assert_eq!(modified_events[1]["task_changed"], json!(false));
    assert_eq!(modified_events[1]["restarted"], json!(false));

    let rep_clear = swarm
        .command("replace")
        .args([
            "2",
            "--name",
            "constructor",
            "--no-brief",
            "--message",
            "Replaced brief-less",
        ])
        .output()
        .expect("replace agent 2 --no-brief");
    assert!(
        rep_clear.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_clear.stderr)
    );
    let rep_stdout = String::from_utf8_lossy(&rep_clear.stdout);
    assert!(rep_stdout.contains("replaced agent 2 live"), "{rep_stdout}");
    assert!(rep_stdout.contains("name constructor"), "{rep_stdout}");

    wait_for("replaced agent 2 started brief-less", || {
        swarm.work(2, "replaced_ready").exists()
    });
    assert!(!swarm.work(2, "ready_1").exists());
    let task2_cleared = read(&swarm.work(2, "seen_task"));
    assert!(!task2_cleared.contains("## Brief"), "{task2_cleared}");
    assert!(
        !task2_cleared.contains("Initial falsifier brief."),
        "{task2_cleared}"
    );
    assert!(
        swarm
            .status()
            .contains("\n2\tconstructor\tmodel-under-test\trunning\t2\t"),
        "{}",
        swarm.status()
    );

    let mod_reattach = swarm
        .command("modify")
        .args(["1", "--brief", alt_brief.to_str().expect("alt_brief")])
        .output()
        .expect("reattach brief to agent 1");
    assert!(
        mod_reattach.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_reattach.stderr)
    );
    assert!(read(&swarm.run.join("agents/1/task.md")).contains("\n## Brief\n\nAlternate brief.\n"));

    let rep_alone = swarm
        .command("replace")
        .args(["1", "--no-brief"])
        .output()
        .expect("replace agent 1 --no-brief alone");
    assert!(
        rep_alone.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_alone.stderr)
    );
    wait_for("replaced agent 1 ready on leg 2", || {
        swarm.work(1, "ready").exists()
            && swarm
                .status()
                .contains("\n1\tbreaker\tmodel-under-test\trunning\t2\t")
    });
    let task1_replaced = read(&swarm.run.join("agents/1/task.md"));
    assert!(!task1_replaced.contains("## Brief"), "{task1_replaced}");
    assert!(
        !task1_replaced.contains("Alternate brief."),
        "{task1_replaced}"
    );

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let offline_mod = swarm
        .command("modify")
        .args(["1", "--no-brief"])
        .output()
        .expect("offline modify --no-brief");
    assert!(!offline_mod.status.success());
    assert!(
        String::from_utf8_lossy(&offline_mod.stderr).contains("is not active"),
        "{}",
        String::from_utf8_lossy(&offline_mod.stderr)
    );

    let offline_rep = swarm
        .command("replace")
        .args(["1", "--no-brief"])
        .output()
        .expect("offline replace --no-brief");
    assert!(!offline_rep.status.success());
    assert!(
        String::from_utf8_lossy(&offline_rep.stderr)
            .contains("live replace options require a running swarm"),
        "{}",
        String::from_utf8_lossy(&offline_rep.stderr)
    );
}

#[test]
fn live_steering_persists_across_stop_and_continue_and_switches_provider_live() {
    let openai_api = MockHttpServer::start("openai-live", false);

    let agent1_script = r#"
python3 - <<'PY'
import json, os, socket

cfg = json.load(open("../config.json"))
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5.0)
s.connect(cfg["proxy_socket"])
s.sendall(b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
chunks = []
while True:
    d = s.recv(4096)
    if not d:
        break
    chunks.append(d)
s.close()
resp = b"".join(chunks).decode("utf-8", "replace")
status_line = resp.splitlines()[0] if resp else ""
with open("probe_provider", "w") as f:
    f.write(cfg.get("provider", "openai-responses"))
with open("probe_model", "w") as f:
    f.write(cfg["model"])
with open("probe_responses_status", "w") as f:
    f.write(status_line)
PY
touch ready
idle
"#;

    let agent2_script = r#"
cp "$session/task.md" seen_task
cp "$session/config.json" seen_cfg
touch ready
idle
"#;

    let swarm = Swarm::new(&[agent1_script, agent2_script])
        .with("sandbox", json!("bwrap"))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(10.0))
        .with("judge_concurrency", json!(1))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", openai_api.port)),
        );
    swarm.add_account(
        "anthropic-2",
        &json!({ "provider": "anthropic", "api_key": "sk-ant-live-switch" }).to_string(),
    );
    let focus_dir = swarm.run.join("focus");
    std::fs::create_dir_all(&focus_dir).expect("mkdir focus");
    let lens_a = focus_dir.join("lens-a.md");
    std::fs::write(&lens_a, "Focus on boundary cases.\n").expect("write lens-a");

    let child = swarm.spawn();
    wait_for("homogeneous run ready", || {
        swarm.work(1, "ready").exists()
            && swarm.work(2, "ready").exists()
            && swarm.run.join("control.sock").exists()
    });
    assert_eq!(read(&swarm.work(1, "probe_provider")), "openai-responses");
    assert!(
        read(&swarm.work(1, "probe_responses_status")).starts_with("HTTP/1.1 200 OK"),
        "{}",
        read(&swarm.work(1, "probe_responses_status"))
    );

    let mod_out = swarm
        .command("modify")
        .args([
            "2",
            "--name",
            "focused",
            "--brief",
            lens_a.to_str().expect("lens_a str"),
            "--model",
            "gpt-tuned",
            "--prices",
            "5,1,15",
            "--message",
            "Focus on boundary cases",
        ])
        .output()
        .expect("modify agent 2 on homogeneous run");
    assert!(
        mod_out.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_out.stderr)
    );
    wait_for("agent 2 restarted with modified brief and model", || {
        read(&swarm.work(2, "seen_task")).contains("Focus on boundary cases.")
            && read(&swarm.work(2, "seen_cfg")).contains("gpt-tuned")
    });

    let no_model_err = swarm
        .command("replace")
        .args(["1", "--provider", "anthropic", "--account", "anthropic-2"])
        .output()
        .expect("replace --provider without --model");
    assert!(!no_model_err.status.success());
    assert!(
        String::from_utf8_lossy(&no_model_err.stderr).contains("--model"),
        "{}",
        String::from_utf8_lossy(&no_model_err.stderr)
    );

    let rep_out = swarm
        .command("replace")
        .args([
            "1",
            "--name",
            "claude-lane",
            "--provider",
            "anthropic",
            "--model",
            "claude-opus-5-5",
            "--account",
            "anthropic-2",
            "--prices",
            "5,0.5,25",
        ])
        .output()
        .expect("replace agent 1 switching provider to anthropic");
    assert!(
        rep_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_out.stderr)
    );
    let rep_stdout = String::from_utf8_lossy(&rep_out.stdout);
    assert!(
        rep_stdout.contains("provider anthropic")
            && rep_stdout.contains("model claude-opus-5-5")
            && rep_stdout.contains("name claude-lane"),
        "{rep_stdout}"
    );
    wait_for("agent 1 live-switched to anthropic proxy", || {
        swarm.work(1, "ready").exists()
            && read(&swarm.work(1, "probe_provider")) == "anthropic"
            && read(&swarm.work(1, "probe_model")) == "claude-opus-5-5"
    });
    assert!(
        read(&swarm.work(1, "probe_responses_status")).starts_with("HTTP/1.1 403 Forbidden"),
        "anthropic proxy must reject /responses after live provider switch: {}",
        read(&swarm.work(1, "probe_responses_status"))
    );

    let ext_out = swarm
        .command("extend")
        .args(["--budget-dollars", "25", "--judge-concurrency", "2"])
        .output()
        .expect("extend budget and concurrency");
    assert!(
        ext_out.status.success(),
        "{}",
        String::from_utf8_lossy(&ext_out.stderr)
    );

    let persisted: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("persisted config.json");
    assert_eq!(persisted["budget_dollars"], json!(25.0));
    assert_eq!(persisted["judge_concurrency"], json!(2));
    assert_eq!(persisted["agents"][0]["name"], json!("claude-lane"));
    assert_eq!(persisted["agents"][0]["provider"], json!("anthropic"));
    assert_eq!(persisted["agents"][0]["account"], json!("anthropic-2"));
    assert_eq!(persisted["agents"][0]["model"], json!("claude-opus-5-5"));
    assert_eq!(persisted["agents"][1]["name"], json!("focused"));
    assert_eq!(persisted["agents"][1]["model"], json!("gpt-tuned"));
    assert_eq!(persisted["agents"][1]["brief"], json!("focus/lens-a.md"));

    let stop_out = swarm.command("stop").output().expect("stop steered run");
    assert!(
        stop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    assert!(finished(child).status.success());

    std::fs::remove_file(swarm.work(1, "ready")).expect("clear a1 ready");
    std::fs::remove_file(swarm.work(2, "ready")).expect("clear a2 ready");

    let cont_child = swarm
        .command("continue")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("continue steered run without manual config edits");
    wait_for("continued run started both steered agents", || {
        swarm.work(1, "ready").exists()
            && swarm.work(2, "ready").exists()
            && swarm.events_named("start").len() == 2
    });
    assert_eq!(read(&swarm.work(1, "probe_provider")), "anthropic");
    assert_eq!(read(&swarm.work(1, "probe_model")), "claude-opus-5-5");
    assert!(read(&swarm.work(2, "seen_task")).contains("Focus on boundary cases."));
    assert!(read(&swarm.work(2, "seen_cfg")).contains("gpt-tuned"));

    let stop2 = swarm.command("stop").output().expect("stop continued run");
    assert!(stop2.status.success());
    assert!(finished(cont_child).status.success());
}

#[test]
fn malformed_auth_base_in_auth_json_is_refused_by_run_and_marked_invalid_by_auth_list() {
    for (index, bad_auth_base) in [
        json!("https://user:pass@evil.example/v1"),
        json!("https://evil.example/v1?x=1"),
        json!("https://evil.example/v1#frag"),
        json!("http://127.0.0.1:0/v1"),
        json!("https://"),
        json!("ftp://evil.example"),
        json!(123),
    ]
    .into_iter()
    .enumerate()
    {
        let account = format!("bad-oauth-{index}");
        let swarm = Swarm::new(&["exit 1"])
            .with("sandbox", json!("bwrap"))
            .with("account", json!(account));
        swarm.add_account(
            &account,
            &json!({
                "provider": "openai-responses",
                "access_token": "tok-access",
                "refresh_token": "tok-refresh",
                "client_id": "client-1",
                "expires_at": 4_102_444_800_u64,
                "auth_base": bad_auth_base,
            })
            .to_string(),
        );
        let error = swarm.refused();
        assert!(
            error.contains("auth_base"),
            "{bad_auth_base}: expected auth_base refusal, got {error}"
        );
        assert!(!swarm.run.join("journal.jsonl").exists());

        let list = Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
            .args(["auth", "list"])
            .output()
            .expect("run smenos auth list");
        assert!(
            list.status.success(),
            "{}",
            String::from_utf8_lossy(&list.stderr)
        );
        let stdout = String::from_utf8_lossy(&list.stdout);
        let expected_line = format!("{account}\topenai-responses\toauth\tinvalid");
        assert!(
            stdout.lines().any(|line| line == expected_line),
            "{bad_auth_base}: expected {expected_line:?} in auth list:\n{stdout}"
        );
    }

    let valid_swarm = Swarm::new(&["exit 1"])
        .with("sandbox", json!("bwrap"))
        .with("account", json!("good-oauth"));
    valid_swarm.add_account(
        "good-oauth",
        &json!({
            "provider": "openai-responses",
            "access_token": "tok-access",
            "refresh_token": "tok-refresh",
            "client_id": "client-1",
            "expires_at": 4_102_444_800_u64,
            "auth_base": "http://[::1]:8080/v1",
        })
        .to_string(),
    );
    let list = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", valid_swarm.root.join("smenos-config"))
        .args(["auth", "list"])
        .output()
        .expect("run smenos auth list for valid ipv6 auth_base");
    assert!(list.status.success());
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line == "good-oauth\topenai-responses\toauth\tvalid"),
        "{stdout}"
    );
}

#[test]
fn live_replace_switching_back_to_top_provider_inherits_top_defaults_and_survives_continue() {
    let openai_api = MockHttpServer::start("openai-top", false);
    let top_api_base = format!("http://127.0.0.1:{}/v1", openai_api.port);

    let agent1_script = r#"
python3 - <<'PY'
import json, socket

cfg = json.load(open("../config.json"))
with open("seen_cfg", "w") as f:
    json.dump(cfg, f)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5.0)
s.connect(cfg["proxy_socket"])
s.sendall(b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
chunks = []
while True:
    d = s.recv(4096)
    if not d:
        break
    chunks.append(d)
s.close()
resp = b"".join(chunks).decode("utf-8", "replace")
with open("probe_status", "w") as f:
    f.write(resp.splitlines()[0] if resp else "")
PY
touch ready
idle
"#;

    let agent2_script = r#"
cp "$session/task.md" seen_task
touch ready
idle
"#;

    let swarm = Swarm::new(&[agent1_script, agent2_script])
        .with("sandbox", json!("bwrap"))
        .with("provider", json!("openai-responses"))
        .with("account", json!("openai-main"))
        .with("model", json!("gpt-top"))
        .with("api_base", json!(top_api_base))
        .with("max_output_tokens", json!(4096))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(10.0));
    swarm.add_account(
        "openai-main",
        &json!({ "provider": "openai-responses", "api_key": "sk-openai-main-top" }).to_string(),
    );
    swarm.add_account(
        "openai",
        &json!({ "provider": "openai-responses", "api_key": "sk-openai-default-wrong" })
            .to_string(),
    );
    swarm.add_account(
        "anthropic",
        &json!({ "provider": "anthropic", "api_key": "sk-ant-default" }).to_string(),
    );

    let fake_home = swarm.root.join("fake-home");
    std::fs::create_dir_all(&fake_home).expect("mkdir fake-home");
    std::fs::write(
        fake_home.join("tilde-brief.md"),
        "Tilde brief lens instructions.\n",
    )
    .expect("write tilde brief");

    let child = swarm.spawn();
    wait_for("initial run ready", || {
        swarm.work(1, "ready").exists()
            && swarm.work(2, "ready").exists()
            && swarm.run.join("control.sock").exists()
    });
    let initial_cfg: Value =
        serde_json::from_str(&read(&swarm.work(1, "seen_cfg"))).expect("initial seen_cfg");
    assert_eq!(initial_cfg["provider"], json!("openai-responses"));
    assert_eq!(initial_cfg["model"], json!("gpt-top"));
    assert_eq!(initial_cfg["api_base"], json!(top_api_base));
    assert_eq!(initial_cfg["max_output_tokens"], json!(4096));
    assert!(read(&swarm.work(1, "probe_status")).starts_with("HTTP/1.1 200 OK"));
    {
        let requests = openai_api.requests.lock().expect("lock requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].headers.get("authorization").map(String::as_str),
            Some("Bearer sk-openai-main-top")
        );
    }

    let mod_tilde = swarm
        .command("modify")
        .env("HOME", &fake_home)
        .args(["2", "--brief", "~/tilde-brief.md"])
        .output()
        .expect("modify agent 2 with tilde brief");
    assert!(
        mod_tilde.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_tilde.stderr)
    );
    assert!(read(&swarm.run.join("agents/2/task.md")).contains("Tilde brief lens instructions."));

    let to_anthropic = swarm
        .command("replace")
        .args(["1", "--provider", "anthropic", "--model", "claude-alt"])
        .output()
        .expect("replace agent 1 to anthropic");
    assert!(
        to_anthropic.status.success(),
        "{}",
        String::from_utf8_lossy(&to_anthropic.stderr)
    );
    wait_for("agent 1 switched to anthropic", || {
        swarm.work(1, "ready").exists()
            && read(&swarm.work(1, "seen_cfg")).contains("\"claude-alt\"")
    });
    let ant_cfg: Value =
        serde_json::from_str(&read(&swarm.work(1, "seen_cfg"))).expect("anthropic seen_cfg");
    assert_eq!(ant_cfg["provider"], json!("anthropic"));
    assert_eq!(ant_cfg["api_base"], json!("https://api.anthropic.com/v1"));
    assert_eq!(ant_cfg["max_output_tokens"], json!(32768));

    let back_to_top = swarm
        .command("replace")
        .args(["1", "--provider", "openai-responses", "--model", "gpt-top"])
        .output()
        .expect("replace agent 1 back to top-level provider");
    assert!(
        back_to_top.status.success(),
        "{}",
        String::from_utf8_lossy(&back_to_top.stderr)
    );
    wait_for(
        "agent 1 switched back to top-level openai-responses",
        || {
            swarm.work(1, "ready").exists()
                && read(&swarm.work(1, "seen_cfg")).contains("\"gpt-top\"")
        },
    );
    let restored_cfg: Value =
        serde_json::from_str(&read(&swarm.work(1, "seen_cfg"))).expect("restored seen_cfg");
    assert_eq!(restored_cfg["provider"], json!("openai-responses"));
    assert_eq!(restored_cfg["model"], json!("gpt-top"));
    assert_eq!(restored_cfg["api_base"], json!(top_api_base));
    assert_eq!(restored_cfg["max_output_tokens"], json!(4096));
    assert!(
        read(&swarm.work(1, "probe_status")).starts_with("HTTP/1.1 200 OK"),
        "{}",
        read(&swarm.work(1, "probe_status"))
    );
    {
        let requests = openai_api.requests.lock().expect("lock requests");
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[1].headers.get("authorization").map(String::as_str),
            Some("Bearer sk-openai-main-top")
        );
    }

    let persisted: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("persisted config.json");
    assert_eq!(persisted["agents"][0], json!({}));

    let stop_out = swarm.command("stop").output().expect("stop run");
    assert!(stop_out.status.success());
    assert!(finished(child).status.success());

    std::fs::remove_file(swarm.work(1, "ready")).expect("clear a1 ready");
    std::fs::remove_file(swarm.work(2, "ready")).expect("clear a2 ready");

    let cont_child = swarm
        .command("continue")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("continue after provider round-trip");
    wait_for("continued run ready after provider round-trip", || {
        swarm.work(1, "ready").exists()
            && swarm.work(2, "ready").exists()
            && swarm.events_named("start").len() == 2
    });
    let continued_cfg: Value =
        serde_json::from_str(&read(&swarm.work(1, "seen_cfg"))).expect("continued seen_cfg");
    assert_eq!(continued_cfg["provider"], json!("openai-responses"));
    assert_eq!(continued_cfg["model"], json!("gpt-top"));
    assert_eq!(continued_cfg["api_base"], json!(top_api_base));
    assert_eq!(continued_cfg["max_output_tokens"], json!(4096));
    assert!(read(&swarm.work(2, "seen_task")).contains("Tilde brief lens instructions."));
    {
        let requests = openai_api.requests.lock().expect("lock requests");
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[2].headers.get("authorization").map(String::as_str),
            Some("Bearer sk-openai-main-top")
        );
    }

    let stop2 = swarm.command("stop").output().expect("stop continued run");
    assert!(stop2.status.success());
    assert!(finished(cont_child).status.success());
}

#[test]
fn live_replace_same_non_top_provider_retains_provider_and_survives_continue() {
    let agent_script = r#"
cp ../config.json seen_cfg
touch ready
idle
"#;

    let swarm = Swarm::new(&[agent_script, agent_script])
        .with("sandbox", json!("bwrap"))
        .with("provider", json!("openai-responses"))
        .with("model", json!("gpt-top"))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(10.0));
    swarm.add_account(
        "openai",
        &json!({ "provider": "openai-responses", "api_key": "sk-openai-top" }).to_string(),
    );
    swarm.add_account(
        "anthropic",
        &json!({ "provider": "anthropic", "api_key": "sk-ant-1" }).to_string(),
    );
    swarm.add_account(
        "ant2",
        &json!({ "provider": "anthropic", "api_key": "sk-ant-2" }).to_string(),
    );

    let child = swarm.spawn();
    wait_for("initial run ready", || {
        swarm.work(1, "ready").exists()
            && swarm.work(2, "ready").exists()
            && swarm.run.join("control.sock").exists()
    });

    let first_replace = swarm
        .command("replace")
        .args([
            "2",
            "--provider",
            "anthropic",
            "--model",
            "claude-4",
            "--prices",
            "3,0.3,15",
        ])
        .output()
        .expect("replace agent 2 to anthropic");
    assert!(
        first_replace.status.success(),
        "{}",
        String::from_utf8_lossy(&first_replace.stderr)
    );
    wait_for("agent 2 running on leg 2 with anthropic", || {
        swarm.work(2, "ready").exists() && swarm.events_named("agent_replaced").len() == 1
    });

    let second_replace = swarm
        .command("replace")
        .args(["2", "--provider", "anthropic", "--account", "ant2"])
        .output()
        .expect("replace agent 2 keeping anthropic and switching account");
    assert!(
        second_replace.status.success(),
        "{}",
        String::from_utf8_lossy(&second_replace.stderr)
    );
    wait_for("agent 2 running on leg 3 with ant2", || {
        swarm.work(2, "ready").exists() && swarm.events_named("agent_replaced").len() == 2
    });

    let persisted: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("persisted config.json");
    assert_eq!(persisted["agents"][1]["provider"], json!("anthropic"));
    assert_eq!(persisted["agents"][1]["account"], json!("ant2"));
    assert_eq!(persisted["agents"][1]["model"], json!("claude-4"));
    assert_eq!(
        persisted["agents"][1]["prices"],
        json!({ "input": 3.0, "cached_input": 0.3, "output": 15.0 })
    );

    let stop_out = swarm.command("stop").output().expect("stop run");
    assert!(stop_out.status.success());
    assert!(finished(child).status.success());

    std::fs::remove_file(swarm.work(1, "ready")).expect("clear a1 ready");
    std::fs::remove_file(swarm.work(2, "ready")).expect("clear a2 ready");

    let cont_child = swarm
        .command("continue")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("continue after same-provider replace");
    wait_for("continued run ready", || {
        swarm.work(1, "ready").exists()
            && swarm.work(2, "ready").exists()
            && swarm.events_named("start").len() == 2
    });

    let continued_cfg: Value =
        serde_json::from_str(&read(&swarm.work(2, "seen_cfg"))).expect("continued agent 2 cfg");
    assert_eq!(continued_cfg["provider"], json!("anthropic"));
    assert_eq!(continued_cfg["model"], json!("claude-4"));

    let stop2 = swarm.command("stop").output().expect("stop continued run");
    assert!(stop2.status.success());
    assert!(finished(cont_child).status.success());
}
