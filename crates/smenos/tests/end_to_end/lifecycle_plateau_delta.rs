use super::*;
use std::sync::{Arc, Mutex};

fn ok_bash(call_id: &str, command: &str, input: u64, output: u64) -> (u16, &'static str, String) {
    (
        200,
        "text/event-stream",
        openai_sse_bash_with_usage(call_id, command, input, output),
    )
}

fn ok_msg(text: &str, input: u64, output: u64) -> (u16, &'static str, String) {
    (
        200,
        "text/event-stream",
        openai_sse_message_with_usage(text, input, output),
    )
}

#[test]
fn three_tool_zero_sub_completed_legs_staggered_latch_quiesced_and_wake_on_modify() {
    let three_tool_w1 = r#"
count=0
if [ -f "$session/home/turns" ]; then count=$(cat "$session/home/turns"); fi
count=$((count + 1))
echo "$count" > "$session/home/turns"
total=0
if [ -f "$ROOT/w1_total_turns" ]; then total=$(cat "$ROOT/w1_total_turns"); fi
total=$((total + 1))
echo "$total" > "$ROOT/w1_total_turns"
if [ "$count" -eq 1 ]; then
    printf '{"event":"tool","command":"ls /baton","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"cat /baton/record.json","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"echo hi > notes.md","exit":0}\n' >> "$session/journal.jsonl"
fi
if [ "$total" -eq 4 ]; then touch "$ROOT/w1_latched"; fi
exit 0
"#;
    let three_tool_w2 = r#"
until [ -e "$ROOT/w1_latched" ]; do :; done
count=0
if [ -f "$session/home/turns" ]; then count=$(cat "$session/home/turns"); fi
count=$((count + 1))
echo "$count" > "$session/home/turns"
if [ "$count" -eq 1 ]; then
    printf '{"event":"tool","command":"ls /baton","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"cat /baton/record.json","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"echo hi > notes.md","exit":0}\n' >> "$session/journal.jsonl"
fi
exit 0
"#;
    let staggered = Swarm::new(&[three_tool_w1, three_tool_w2])
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0));
    staggered.ended("stalled");
    let resets = staggered.events_named("leg_reset");
    assert_eq!(resets.len(), 4, "{resets:?}");
    assert!(resets.iter().all(|r| r["reason"] == "completed"));

    let noop_w1 = r#"
count=0
if [ -f "$session/home/turns" ]; then count=$(cat "$session/home/turns"); fi
count=$((count + 1))
echo "$count" > "$session/home/turns"
total=0
if [ -f "$ROOT/n1_total" ]; then total=$(cat "$ROOT/n1_total"); fi
total=$((total + 1))
echo "$total" > "$ROOT/n1_total"
if [ "$count" -eq 1 ]; then
    printf '{"event":"tool","command":"a","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"b","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"c","exit":0}\n' >> "$session/journal.jsonl"
fi
if [ "$total" -eq 4 ]; then touch "$ROOT/n1_latched"; fi
exit 0
"#;
    let noop_w2 = r#"
until [ -e "$ROOT/n2_go" ]; do :; done
count=0
if [ -f "$session/home/turns" ]; then count=$(cat "$session/home/turns"); fi
count=$((count + 1))
echo "$count" > "$session/home/turns"
if [ "$count" -eq 1 ]; then
    printf '{"event":"tool","command":"a","exit":0}\n' >> "$session/journal.jsonl"
fi
exit 0
"#;
    let noop_swarm = Swarm::new(&[noop_w1, noop_w2])
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0));
    let mut noop_child = noop_swarm.spawn();
    wait_for("agent 1 latched before noop modify", || {
        noop_swarm
            .events_named("leg_reset")
            .iter()
            .filter(|r| r["agent"] == 1)
            .count()
            == 2
    });
    let noop_out = noop_swarm
        .command("modify")
        .args(["1", "--name", "renamed-while-latched"])
        .output()
        .expect("noop modify");
    assert!(
        noop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&noop_out.stderr)
    );
    std::fs::write(noop_swarm.root.join("n2_go"), "").expect("release w2");
    exited(&mut noop_child);
    noop_swarm.wait_end("stalled");
    assert_eq!(noop_swarm.events_named("leg_reset").len(), 4);

    let wake_worker1 = r#"
if [ -f "$session/home/seen_steer" ]; then
    touch "$ROOT/a1_woke"
    idle
fi
for f in "$session"/inbox/*modified*.md; do
    if [ -e "$f" ]; then
        touch "$session/home/seen_steer"
        touch "$ROOT/a1_woke"
        idle
    fi
done
count=0
if [ -f "$session/home/turns" ]; then count=$(cat "$session/home/turns"); fi
count=$((count + 1))
echo "$count" > "$session/home/turns"
if [ "$count" -eq 1 ]; then
    printf '{"event":"tool","command":"a","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"b","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"c","exit":0}\n' >> "$session/journal.jsonl"
fi
exit 0
"#;
    let wake_swarm = Swarm::new(&[wake_worker1, r#"touch "$ROOT/a2_idle"; idle"#])
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0));
    let mut child = wake_swarm.spawn();
    wait_for("agent 1 latched on leg 3", || {
        wake_swarm
            .events_named("leg_reset")
            .iter()
            .filter(|r| r["agent"] == 1)
            .count()
            == 2
            && wake_swarm.root.join("a2_idle").exists()
    });
    let starts_before = wake_swarm
        .events_named("agent_start")
        .iter()
        .filter(|e| e["agent"] == 1)
        .count();
    let out = wake_swarm
        .command("modify")
        .args(["1", "--message", "try a new angle"])
        .output()
        .expect("modify wake");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    wait_for("agent 1 woke on steering", || {
        wake_swarm.root.join("a1_woke").exists()
    });
    let starts_after = wake_swarm
        .events_named("agent_start")
        .iter()
        .filter(|e| e["agent"] == 1)
        .count();
    assert!(starts_after > starts_before);
    signal(&child, "TERM");
    exited(&mut child);
    wake_swarm.wait_end("interrupted");
}

#[test]
fn blind_slot_rotates_past_two_zero_sub_completed_legs_while_observe_quiesces_and_wakes_on_baton_move()
 {
    let blind_worker = r#"
until [ -e "$ROOT/start_blind" ]; do :; done
count=0
if [ -f "$session/home/turns" ]; then count=$(cat "$session/home/turns"); fi
count=$((count + 1))
echo "$count" > "$session/home/turns"
if [ "$count" -eq 1 ]; then
    legs=0
    if [ -f "$ROOT/blind_legs" ]; then legs=$(cat "$ROOT/blind_legs"); fi
    legs=$((legs + 1))
    echo "$legs" > "$ROOT/blind_legs"
    if [ "$legs" -ge 3 ]; then
        touch "$ROOT/blind_reached_leg3"
        until [ -e "$ROOT/allow_blind_submit" ]; do :; done
        printf '{"status":"valid","key":"blind/leg3","feedback":"found on leg 3"}\n' > poc.json
        n=$(submit poc.json)
        await judged "$n"
        touch "$ROOT/blind_submitted"
        idle
    fi
    printf '{"event":"tool","command":"echo probe1","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"echo probe2","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"echo probe3","exit":0}\n' >> "$session/journal.jsonl"
fi
exit 0
"#;
    let observe_worker = r#"
count=0
if [ -f "$session/home/turns" ]; then count=$(cat "$session/home/turns"); fi
count=$((count + 1))
echo "$count" > "$session/home/turns"
if [ "$count" -eq 1 ]; then
    legs=0
    if [ -f "$ROOT/obs_legs" ]; then legs=$(cat "$ROOT/obs_legs"); fi
    legs=$((legs + 1))
    echo "$legs" > "$ROOT/obs_legs"
    if [ "$legs" -ge 3 ]; then
        touch "$ROOT/obs_leg3_started"
        idle
    fi
    printf '{"event":"tool","command":"ls /baton","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"cat /baton/catalog.json","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"echo obs","exit":0}\n' >> "$session/journal.jsonl"
fi
exit 0
"#;
    let swarm = Swarm::new(&[blind_worker, observe_worker])
        .manifest_json(json!({
            "roles": {
                "explorer": "blind",
                "observer": "observe"
            },
            "objective": { "kind": "catalog" },
            "judge": {
                "sandbox": "none",
                "command": "cat poc.json",
                "time_limit_seconds": 30,
                "memory_bytes": DEFAULT_MEMORY_BYTES
            }
        }))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0))
        .with(
            "agents",
            json!([
                { "role": "explorer" },
                { "role": "observer" }
            ]),
        );
    let mut child = swarm.spawn();

    wait_for("observe slot completes two zero-sub legs", || {
        swarm
            .events_named("leg_reset")
            .iter()
            .filter(|r| r["agent"] == 2 && r["reason"] == "completed")
            .count()
            == 2
            && swarm
                .events_named("agent_start")
                .iter()
                .any(|e| e["agent"] == 1)
    });
    assert!(!swarm.root.join("obs_leg3_started").exists());
    assert_eq!(
        swarm
            .events_named("agent_start")
            .iter()
            .filter(|e| e["agent"] == 2)
            .count(),
        4
    );

    std::fs::write(swarm.root.join("start_blind"), "").expect("release blind slot");
    wait_for("blind slot reaches leg 3 without quiescing", || {
        assert!(
            swarm.events_named("end").is_empty(),
            "run ended prematurely before blind slot started leg 3: {:?}",
            swarm.events()
        );
        swarm.root.join("blind_reached_leg3").exists()
    });

    assert_eq!(
        swarm
            .events_named("leg_reset")
            .iter()
            .filter(|r| r["agent"] == 1 && r["reason"] == "completed")
            .count(),
        2
    );
    assert_eq!(
        swarm
            .events_named("agent_start")
            .iter()
            .filter(|e| e["agent"] == 1)
            .count(),
        5
    );
    assert!(
        !swarm.root.join("obs_leg3_started").exists(),
        "observe slot must remain quiesced until baton moves"
    );
    assert_eq!(
        swarm
            .events_named("agent_start")
            .iter()
            .filter(|e| e["agent"] == 2)
            .count(),
        4
    );

    std::fs::write(swarm.root.join("allow_blind_submit"), "").expect("allow blind submit");
    wait_for(
        "observe slot wakes on baton move after blind leg 3 submission",
        || {
            swarm.root.join("blind_submitted").exists()
                && swarm.root.join("obs_leg3_started").exists()
        },
    );
    assert_eq!(
        swarm
            .events_named("agent_start")
            .iter()
            .filter(|e| e["agent"] == 2)
            .count(),
        5
    );

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");
}

#[test]
fn anthropic_allowlist_defaults_and_sonnet46_64k_output_and_unknown_fallback() {
    let (ant_port, _) = spawn_concurrent_mock_model_server(|_, _| {
        (
            200,
            "application/json",
            json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "text", "text": "ok" }],
                "stop_reason": "end_turn",
                "usage": { "input_tokens": 10, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0, "output_tokens": 5 }
            })
            .to_string(),
        )
    });
    let swarm = Swarm::new(&[r#"touch "$ROOT/ready"; idle"#])
        .with("provider", json!("anthropic"))
        .with("api_base", json!(format!("http://127.0.0.1:{ant_port}/v1")))
        .with("model", json!("claude-opus-4-6"))
        .with("minutes", json!(2.0))
        .with("budget_dollars", json!(50.0))
        .with(
            "prices",
            json!({ "input": 5.0, "cached_input": 0.5, "output": 25.0 }),
        );
    swarm.add_account(
        "anthropic",
        r#"{"provider":"anthropic","api_key":"sk-ant-test-key"}"#,
    );
    let mut child = swarm.spawn();
    wait_for("anthropic slot ready", || swarm.root.join("ready").exists());

    let cases = [
        ("claude-opus-4-6", 960_000, 128_000),
        ("claude-opus-4-7", 960_000, 128_000),
        ("claude-opus-5-5", 960_000, 128_000),
        ("claude-fable-5-2", 960_000, 128_000),
        ("claude-sonnet-5-0", 960_000, 128_000),
        ("claude-sonnet-4-6", 960_000, 64_000),
        ("claude-sonnet-4-6-20260201", 960_000, 64_000),
        ("anthropic/claude-opus-4-6", 960_000, 128_000),
        ("claude-experimental-alias", 200_000, 64_000),
        ("claude-haiku-4-5", 200_000, 64_000),
    ];
    for (model, expected_ctx, expected_out) in cases {
        let out = swarm
            .command("modify")
            .args(["1", "--model", model])
            .output()
            .expect("modify model");
        assert!(
            out.status.success(),
            "{model}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let cfg: Value =
            serde_json::from_str(&read(&swarm.run.join("agents/1/config.json"))).expect("cfg");
        assert_eq!(
            (
                cfg["context_window_tokens"].as_u64(),
                cfg["max_output_tokens"].as_u64()
            ),
            (Some(expected_ctx), Some(expected_out)),
            "model {model}"
        );
    }

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");
}

#[test]
fn referee_model_requires_bwrap_command_referee_and_legacy_plateau_is_rejected() {
    let manifest_legacy_str = json!({
        "objective": { "kind": "single-direction", "direction": "higher" },
        "judge": {
            "sandbox": "none",
            "command": "cat poc.json",
            "time_limit_seconds": 30,
            "memory_bytes": 67_108_864
        },
        "referee": "plateau"
    });
    let swarm_legacy = Swarm::new(&["exit 0"]).manifest_json(manifest_legacy_str);
    swarm_legacy.config_write();
    let legacy_out = swarm_legacy
        .command("check")
        .output()
        .expect("check legacy str");
    assert!(!legacy_out.status.success());
    assert!(
        String::from_utf8_lossy(&legacy_out.stderr).contains("removed"),
        "{}",
        String::from_utf8_lossy(&legacy_out.stderr)
    );

    let manifest_legacy_obj = json!({
        "objective": { "kind": "single-direction", "direction": "higher" },
        "judge": {
            "sandbox": "none",
            "command": "cat poc.json",
            "time_limit_seconds": 30,
            "memory_bytes": 67_108_864
        },
        "referee": { "kind": "plateau", "check_every_turns": 10 }
    });
    let swarm_obj = Swarm::new(&["exit 0"]).manifest_json(manifest_legacy_obj);
    swarm_obj.config_write();
    let obj_out = swarm_obj
        .command("check")
        .output()
        .expect("check legacy obj");
    assert!(!obj_out.status.success());
    assert!(
        String::from_utf8_lossy(&obj_out.stderr).contains("no longer accept \"kind\""),
        "{}",
        String::from_utf8_lossy(&obj_out.stderr)
    );

    let manifest_relay = json!({
        "objective": { "kind": "single-direction", "direction": "higher" },
        "judge": {
            "sandbox": "none",
            "command": "cat poc.json",
            "time_limit_seconds": 30,
            "memory_bytes": 67_108_864
        },
        "referee": "relay"
    });
    let swarm_relay = Swarm::new(&["exit 0"]).manifest_json(manifest_relay).with(
        "referee_model",
        json!({
            "provider": "openai-responses",
            "model": "ref-m",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );
    swarm_relay.config_write();
    let relay_out = swarm_relay
        .command("check")
        .output()
        .expect("check relay with referee_model");
    assert!(!relay_out.status.success());
    assert!(
        String::from_utf8_lossy(&relay_out.stderr).contains("referee_model requires"),
        "{}",
        String::from_utf8_lossy(&relay_out.stderr)
    );
}

#[test]
fn cap_warned_persists_until_limit_raised_below_warning_threshold() {
    let calls = Arc::new(Mutex::new(0_usize));
    let calls_bg = Arc::clone(&calls);
    let call2_input = Arc::new(Mutex::new(String::new()));
    let call2_input_bg = Arc::clone(&call2_input);
    let call3_input = Arc::new(Mutex::new(String::new()));
    let call3_input_bg = Arc::clone(&call3_input);
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let gate_rx_bg = Arc::clone(&gate_rx);
    let (sent_tx, sent_rx) = mpsc::channel::<()>();
    let sent_tx = Arc::new(Mutex::new(Some(sent_tx)));
    let sent_tx_bg = Arc::clone(&sent_tx);
    let (call3_tx, call3_rx) = mpsc::channel::<()>();
    let call3_tx = Arc::new(Mutex::new(Some(call3_tx)));
    let call3_tx_bg = Arc::clone(&call3_tx);
    let (hold3_tx, hold3_rx) = mpsc::channel::<()>();
    let hold3_rx = Arc::new(Mutex::new(hold3_rx));
    let hold3_rx_bg = Arc::clone(&hold3_rx);

    let (port, _) = spawn_concurrent_mock_model_server(move |body, _| {
        let mut g = calls_bg.lock().expect("calls");
        *g += 1;
        let call = *g;
        drop(g);
        match call {
            1 => ok_bash("cw_1", "echo work > note.txt", 86_000, 1_000),
            2 => {
                *call2_input_bg.lock().expect("c2i") = body["input"].to_string();
                if let Some(tx) = sent_tx_bg.lock().expect("tx").take() {
                    let _ = tx.send(());
                }
                let _ = gate_rx_bg.lock().expect("rx").recv();
                ok_msg("Pausing after steering.", 1_000, 100)
            }
            3 => {
                *call3_input_bg.lock().expect("c3i") = body["input"].to_string();
                if let Some(tx) = call3_tx_bg.lock().expect("c3tx").take() {
                    let _ = tx.send(());
                }
                let _ = hold3_rx_bg.lock().expect("h3rx").recv();
                ok_msg("Still leg 1.", 1_000, 100)
            }
            _ => ok_msg("Still leg 1.", 1_000, 100),
        }
    });
    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0))
        .with("leg_dollars", json!(50.0))
        .with("context_window_tokens", json!(100_000))
        .with(
            "prices",
            json!({ "input": 1.0, "cached_input": 0.1, "output": 1.0 }),
        );
    write_valid_openai_auth(&swarm);
    let mut child = swarm.spawn();

    sent_rx.recv().expect("turn 2 reached");
    wait_for("wrap-up context warning delivered", || {
        call2_input
            .lock()
            .expect("c2i")
            .contains("reached 85% of its context window")
            || std::fs::read_dir(swarm.run.join("agents/1/inbox"))
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .any(|e| e.file_name().to_string_lossy().contains("wrap-up-context"))
    });
    let mod_out = swarm
        .command("modify")
        .args(["1", "--message", "try one more idea"])
        .output()
        .expect("modify keep cap warned");
    assert!(
        mod_out.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_out.stderr)
    );
    gate_tx.send(()).expect("release turn 2");
    call3_rx.recv().expect("turn 3 reached");
    let seen_call3 = call3_input.lock().expect("c3i").clone();
    assert!(
        seen_call3.contains("reply without a tool call to end this leg cleanly"),
        "CapWarned must remain active when context is still >= 85%: {seen_call3}"
    );
    assert!(
        swarm.events_named("leg_reset").is_empty(),
        "{:?}",
        swarm.events_named("leg_reset")
    );
    hold3_tx.send(()).expect("release turn 3");

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let ext_calls = Arc::new(Mutex::new(0_usize));
    let ext_calls_bg = Arc::clone(&ext_calls);
    let ext_c2 = Arc::new(Mutex::new(String::new()));
    let ext_c2_bg = Arc::clone(&ext_c2);
    let ext_c3 = Arc::new(Mutex::new(String::new()));
    let ext_c3_bg = Arc::clone(&ext_c3);
    let (egate_tx, egate_rx) = mpsc::channel::<()>();
    let egate_rx = Arc::new(Mutex::new(egate_rx));
    let egate_rx_bg = Arc::clone(&egate_rx);
    let (esent_tx, esent_rx) = mpsc::channel::<()>();
    let esent_tx = Arc::new(Mutex::new(Some(esent_tx)));
    let esent_tx_bg = Arc::clone(&esent_tx);
    let (ec3_tx, ec3_rx) = mpsc::channel::<()>();
    let ec3_tx = Arc::new(Mutex::new(Some(ec3_tx)));
    let ec3_tx_bg = Arc::clone(&ec3_tx);
    let (ehold_tx, ehold_rx) = mpsc::channel::<()>();
    let ehold_rx = Arc::new(Mutex::new(ehold_rx));
    let ehold_rx_bg = Arc::clone(&ehold_rx);

    let (port2, _) = spawn_concurrent_mock_model_server(move |body, _| {
        let mut g = ext_calls_bg.lock().expect("calls2");
        *g += 1;
        let call = *g;
        drop(g);
        match call {
            1 => ok_bash("bw_1", "echo work > note.txt", 90_000, 0),
            2 => {
                *ext_c2_bg.lock().expect("ec2") = body["input"].to_string();
                if let Some(tx) = esent_tx_bg.lock().expect("etx").take() {
                    let _ = tx.send(());
                }
                let _ = egate_rx_bg.lock().expect("erx").recv();
                ok_msg("Checking extended leg budget.", 1_000, 0)
            }
            3 => {
                *ext_c3_bg.lock().expect("ec3") = body["input"].to_string();
                if let Some(tx) = ec3_tx_bg.lock().expect("ec3tx").take() {
                    let _ = tx.send(());
                }
                let _ = ehold_rx_bg.lock().expect("ehrx").recv();
                ok_msg("Continuing leg 1.", 1_000, 0)
            }
            _ => ok_msg("Continuing leg 1.", 1_000, 0),
        }
    });
    let swarm2 = configure_real_agent(Swarm::new(&["exit 1"]), port2)
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0))
        .with("leg_dollars", json!(1.0))
        .with("context_window_tokens", json!(500_000))
        .with(
            "prices",
            json!({ "input": 10.0, "cached_input": 1.0, "output": 10.0 }),
        );
    write_valid_openai_auth(&swarm2);
    let mut child2 = swarm2.spawn();

    esent_rx.recv().expect("turn 2 reached");
    wait_for("wrap-up budget warning delivered", || {
        ext_c2
            .lock()
            .expect("ec2")
            .contains("reached 85% of its leg budget")
            || std::fs::read_dir(swarm2.run.join("agents/1/inbox"))
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .any(|e| e.file_name().to_string_lossy().contains("wrap-up-budget"))
    });
    let ext_out = swarm2
        .command("extend")
        .args(["--leg-dollars", "10.0"])
        .output()
        .expect("extend leg dollars");
    assert!(
        ext_out.status.success(),
        "{}",
        String::from_utf8_lossy(&ext_out.stderr)
    );
    egate_tx.send(()).expect("release turn 2");
    ec3_rx.recv().expect("turn 3 reached");
    let seen_ext_call3 = ext_c3.lock().expect("ec3").clone();
    assert!(
        !seen_ext_call3.contains("reply without a tool call to end this leg cleanly"),
        "extend raising leg_dollars below 85% must clear CapWarned: {seen_ext_call3}"
    );
    assert!(
        swarm2.events_named("leg_reset").is_empty(),
        "{:?}",
        swarm2.events_named("leg_reset")
    );
    ehold_tx.send(()).expect("release turn 3");

    signal(&child2, "TERM");
    exited(&mut child2);
    swarm2.wait_end("interrupted");
}

#[test]
fn min_leg_fraction_persists_early_exit_and_carries_isolated_leg_summary_and_prior_legs() {
    for bad in [
        json!(0.0),
        json!(0.005),
        json!(-0.2),
        json!(0.86),
        json!(1.5),
    ] {
        let bad_swarm = Swarm::new(&["exit 0"]).with("min_leg_fraction", bad.clone());
        bad_swarm.config_write();
        let out = bad_swarm.command("check").output().expect("check bad");
        assert!(!out.status.success(), "expected failure for {bad}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("give a finite fraction in [0.01, 0.85]"),
            "{bad}: {err}"
        );
    }

    let calls1 = Arc::new(Mutex::new(0_usize));
    let calls1_bg = Arc::clone(&calls1);
    let calls2 = Arc::new(Mutex::new(0_usize));
    let calls2_bg = Arc::clone(&calls2);
    let persist_input = Arc::new(Mutex::new(String::new()));
    let persist_input_bg = Arc::clone(&persist_input);
    let (obs1_settled_tx, obs1_settled_rx) = mpsc::channel::<()>();
    let obs1_settled_rx = Arc::new(Mutex::new(Some(obs1_settled_rx)));
    let obs1_settled_rx_bg = Arc::clone(&obs1_settled_rx);
    let (peer_done_tx, peer_done_rx) = mpsc::channel::<()>();
    let peer_done_rx = Arc::new(Mutex::new(Some(peer_done_rx)));
    let peer_done_rx_bg = Arc::clone(&peer_done_rx);
    let (cand_settled_tx, cand_settled_rx) = mpsc::channel::<()>();
    let cand_settled_rx = Arc::new(Mutex::new(Some(cand_settled_rx)));
    let cand_settled_rx_bg = Arc::clone(&cand_settled_rx);
    let (leg3_ready_tx, leg3_ready_rx) = mpsc::channel::<()>();
    let leg3_ready_tx = Arc::new(Mutex::new(Some(leg3_ready_tx)));
    let leg3_ready_tx_bg = Arc::clone(&leg3_ready_tx);
    let (leg4_done_tx, leg4_done_rx) = mpsc::channel::<()>();
    let leg4_done_tx = Arc::new(Mutex::new(Some(leg4_done_tx)));
    let leg4_done_tx_bg = Arc::clone(&leg4_done_tx);
    let (hold_tx, hold_rx) = mpsc::channel::<()>();
    let hold_rx = Arc::new(Mutex::new(hold_rx));
    let hold_rx_bg = Arc::clone(&hold_rx);
    let (obs_hold_tx, obs_hold_rx) = mpsc::channel::<()>();
    let obs_hold_rx = Arc::new(Mutex::new(obs_hold_rx));
    let obs_hold_rx_bg = Arc::clone(&obs_hold_rx);

    let (port, _) = spawn_concurrent_mock_model_server(move |body, _| {
        let raw_in = body["input"].to_string();
        let is_observer = body["model"] == "observer-model";
        if is_observer {
            let mut g2 = calls2_bg.lock().expect("c2");
            *g2 += 1;
            let c2 = *g2;
            drop(g2);
            return match c2 {
                1 => ok_bash(
                    "obs_1",
                    "printf '{\"status\":\"valid\",\"key\":\"peer/secret-key\",\"feedback\":\"peer_ok_secret\"}\\n' > poc.json && submit poc.json",
                    5_000,
                    100,
                ),
                2 => {
                    if let Some(rx) = obs1_settled_rx_bg.lock().expect("o1rx").take() {
                        let _ = rx.recv();
                    }
                    ok_bash(
                        "obs_2",
                        "printf '{\"status\":\"invalid\",\"code\":\"peer_secret_code\",\"feedback\":\"peer_bad_secret\"}\\n' > bad.json && submit bad.json",
                        6_000,
                        100,
                    )
                }
                _ => {
                    let _ = obs_hold_rx_bg.lock().expect("ohrx").recv();
                    ok_msg("observer waiting", 7_000, 50)
                }
            };
        }

        let mut g1 = calls1_bg.lock().expect("c1");
        *g1 += 1;
        let c1 = *g1;
        drop(g1);
        match c1 {
            1 => {
                if let Some(rx) = peer_done_rx_bg.lock().expect("prx").take() {
                    let _ = rx.recv();
                }
                ok_bash(
                    "b_1",
                    "echo 'alive' > proto.py && printf '# Leg 1 Summary\\nDegree-4 ideal failed on 47-gate Tseitin.\\n' > LEG_SUMMARY.md && printf '{\"status\":\"invalid\",\"code\":\"lemma_gap\",\"feedback\":\"degree-4 ideal missing 1 in J4\"}\\n' > cand.json && submit cand.json",
                    25_000,
                    500,
                )
            }
            2 => {
                if let Some(rx) = cand_settled_rx_bg.lock().expect("csrx").take() {
                    let _ = rx.recv();
                }
                ok_msg(
                    "Attempt 1 rejected with lemma gap; pausing below floor.",
                    28_000,
                    200,
                )
            }
            3 => {
                *persist_input_bg.lock().expect("pi") = raw_in;
                ok_bash(
                    "b_2",
                    "test -f proto.py && printf 'Pivoted on same leg.\\n' >> LEG_SUMMARY.md && cp LEG_SUMMARY.md \"$SMENOS_SESSION/home/leg1_pivoted_summary.md\"",
                    75_000,
                    400,
                )
            }
            4 => ok_msg("Reached 75% floor; ready to rotate.", 76_000, 100),
            5 => ok_msg("Confirming clean leg rotation.", 77_000, 50),
            6 => ok_bash(
                "b_3",
                "test ! -e proto.py && cp LEG_SUMMARY.md \"$SMENOS_SESSION/home/leg2_summary.md\" && cp PRIOR_LEGS.md \"$SMENOS_SESSION/home/leg2_prior.md\" && cp \"$SMENOS_BATON/self_settled.json\" \"$SMENOS_SESSION/home/leg2_self_settled.json\" && ls -A \"$SMENOS_BATON\" | sort > \"$SMENOS_SESSION/home/leg2_baton_ls\"",
                15_000,
                300,
            ),
            7 => ok_msg("Stuck below floor reply 1.", 18_000, 50),
            8 => ok_msg("Stuck below floor reply 2.", 19_000, 50),
            9 => ok_msg("Stuck below floor reply 3.", 20_000, 50),
            10 => ok_msg("Confirming escape-hatch wrap-up rotation.", 21_000, 50),
            11 => ok_bash(
                "b_4",
                "printf 'Replaced summary must not leak.\\n' > LEG_SUMMARY.md && touch \"$SMENOS_SESSION/home/leg3_wrote_summary\"",
                12_000,
                100,
            ),
            12 => {
                if let Some(tx) = leg3_ready_tx_bg.lock().expect("l3tx").take() {
                    let _ = tx.send(());
                }
                let _ = hold_rx_bg.lock().expect("hrx1").recv();
                ok_msg("leg 3 holding for replace", 13_000, 50)
            }
            13 => ok_bash(
                "b_5",
                "test ! -e LEG_SUMMARY.md && test -f PRIOR_LEGS.md && touch \"$SMENOS_SESSION/home/leg4_replace_clean\"",
                10_000,
                100,
            ),
            _ => {
                if let Some(tx) = leg4_done_tx_bg.lock().expect("l4tx").take() {
                    let _ = tx.send(());
                }
                let _ = hold_rx_bg.lock().expect("hrx2").recv();
                ok_msg("leg 4 holding", 12_000, 50)
            }
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1", "exit 1"]), port)
        .manifest_json(json!({
            "roles": {
                "explorer": "blind",
                "observer": "observe"
            },
            "objective": { "kind": "catalog" },
            "judge": {
                "sandbox": "none",
                "command": "cat poc.json 2>/dev/null || cat bad.json 2>/dev/null || cat cand.json",
                "time_limit_seconds": 30,
                "memory_bytes": DEFAULT_MEMORY_BYTES
            }
        }))
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0))
        .with("context_window_tokens", json!(100_000))
        .with("min_leg_fraction", json!(0.70))
        .with(
            "prices",
            json!({ "input": 1.0, "cached_input": 0.1, "output": 1.0 }),
        )
        .with(
            "agents",
            json!([
                { "role": "explorer", "model": "explorer-model" },
                { "role": "observer", "model": "observer-model", "min_leg_fraction": 0.50 }
            ]),
        );
    write_valid_openai_auth(&swarm);
    let mut child = swarm.spawn();

    wait_for("observer first submission settled", || {
        !swarm.events_named("result").is_empty()
    });
    obs1_settled_tx
        .send(())
        .expect("release observer second submission");
    wait_for("observer valid and invalid submissions settled", || {
        swarm.events_named("result").len() >= 2
    });
    peer_done_tx.send(()).expect("release explorer turn 1");
    wait_for("explorer leg 1 cand.json settled", || {
        swarm.events_named("result").len() >= 3
    });
    cand_settled_tx
        .send(())
        .expect("release explorer turn 2 after cand.json settled");

    leg3_ready_rx
        .recv()
        .expect("explorer verified leg 2 state and entered leg 3");

    let seen_persist = persist_input.lock().expect("pi").clone();
    assert!(
        seen_persist.contains("LEG_SUMMARY.md")
            && !seen_persist.contains("reply without tool calls on this turn to cleanly rotate"),
        "below min_leg_fraction exit must send persistence prompt instead of wrap-up: {seen_persist}"
    );

    let resets: Vec<Value> = swarm
        .events_named("leg_reset")
        .into_iter()
        .filter(|r| r["agent"] == 1)
        .collect();
    assert_eq!(resets.len(), 2, "{resets:?}");
    assert_eq!(resets[0]["reason"], "completed");
    assert_eq!(resets[1]["reason"], "completed");

    let leg2_summary = read(&swarm.run.join("leg-archives/1/2/LEG_SUMMARY.md"));
    assert!(
        leg2_summary.contains("Degree-4 ideal failed")
            && leg2_summary.contains("Pivoted on same leg."),
        "{leg2_summary}"
    );
    let leg3_prior = read(&swarm.run.join("agents/1/work/PRIOR_LEGS.md"));
    assert!(leg3_prior.contains("lemma_gap"), "{leg3_prior}");
    assert!(
        leg3_prior.contains("degree-4 ideal missing 1 in J4"),
        "{leg3_prior}"
    );
    assert!(!leg3_prior.contains("peer/secret-key"), "{leg3_prior}");
    assert!(!leg3_prior.contains("peer_secret_code"), "{leg3_prior}");
    assert!(!leg3_prior.contains("peer_bad_secret"), "{leg3_prior}");
    assert!(!leg3_prior.contains("peer_ok_secret"), "{leg3_prior}");

    let rep_out = swarm
        .command("replace")
        .args(["1", "--message", "fresh slot start"])
        .output()
        .expect("replace agent 1");
    assert!(
        rep_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_out.stderr)
    );
    leg4_done_rx
        .recv()
        .expect("replaced leg 4 verified LEG_SUMMARY.md cleared");
    assert!(swarm.run.join("agents/1/home/leg4_replace_clean").exists());

    let _ = hold_tx.send(());
    let _ = obs_hold_tx.send(());
    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");
}
