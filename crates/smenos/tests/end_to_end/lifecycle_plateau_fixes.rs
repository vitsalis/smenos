use super::*;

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
fn clean_exit_zero_wrap_up_rotates_leg_and_archives_workspace_under_two_mib_cap() {
    use std::sync::{Arc, Mutex};

    let calls = Arc::new(Mutex::new(0_usize));
    let seen_inputs = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls_bg = Arc::clone(&calls);
    let inputs_bg = Arc::clone(&seen_inputs);

    let (port, _reqs) = spawn_concurrent_mock_model_server(move |body, _| {
        let input_str = body["input"].to_string();
        inputs_bg.lock().expect("inputs").push(input_str);
        let mut g = calls_bg.lock().expect("calls");
        *g += 1;
        let call = *g;
        drop(g);

        match call {
            1 => ok_bash(
                "w_c1",
                "printf '# Notes\\nTested branch A; preflight failed on bound.\\n' > NOTES.md && mkdir -p sub && printf 'x = 42\\n' > sub/notes.py && ln -s /etc/passwd escape_link && head -c 1572864 /dev/zero > blob_a.bin && head -c 1572864 /dev/zero > blob_b.bin",
                86_000,
                1_000,
            ),
            2 => ok_msg("Finished initial exploration.", 1_000, 100),
            3 => ok_msg("Stopping cleanly to rotate.", 1_000, 100),
            _ => ok_msg("Leg 2 idle.", 200, 20),
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0))
        .with("leg_dollars", json!(1.0))
        .with("context_window_tokens", json!(100_000))
        .with(
            "prices",
            json!({ "input": 10.0, "cached_input": 1.0, "output": 10.0 }),
        );
    write_valid_openai_auth(&swarm);

    swarm.ended("stalled");

    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 1, "{resets:?}");
    assert_eq!(resets[0]["reason"], "completed");
    assert_eq!(resets[0]["from_leg"], 1);
    assert_eq!(resets[0]["leg"], 2);

    let archive_dir = swarm.run.join("leg-archives/1/1");
    assert_eq!(
        read(&archive_dir.join("NOTES.md")),
        "# Notes\nTested branch A; preflight failed on bound.\n"
    );
    assert_eq!(read(&archive_dir.join("sub/notes.py")), "x = 42\n");
    assert!(!archive_dir.join("escape_link").exists());
    let blob_count = ["blob_a.bin", "blob_b.bin"]
        .iter()
        .filter(|name| archive_dir.join(name).exists())
        .count();
    assert_eq!(
        blob_count, 1,
        "2 MiB archive cap must admit at most one 1.5 MiB blob"
    );

    let inputs = seen_inputs.lock().expect("inputs");
    let joined = inputs.join("\n");
    assert!(
        joined.contains(
            "ONLY if you already have a candidate that passes all package validity checks"
        ),
        "85% wrap-up warning must guard against invalid submissions: {joined}"
    );
    assert!(
        !joined.contains("Do not end your turn just to wait, poll, or reset context"),
        "post-work exit 0 must not scold the agent: {joined}"
    );

    let calls2 = Arc::new(Mutex::new(0_usize));
    let inputs2 = Arc::new(Mutex::new(Vec::<String>::new()));
    let c2_bg = Arc::clone(&calls2);
    let i2_bg = Arc::clone(&inputs2);
    let (port2, _) = spawn_concurrent_mock_model_server(move |body, _| {
        i2_bg.lock().expect("i2").push(body["input"].to_string());
        let mut g = c2_bg.lock().expect("c2");
        *g += 1;
        let call = *g;
        drop(g);
        match call {
            1 => ok_bash("e_c1", "printf 'draft\\n' > draft.md", 200, 50),
            2 => ok_msg("Stopping without 85% cap.", 250, 30),
            3 => ok_bash("e_c2", "printf 'dead end summary\\n' > summary.md", 300, 40),
            4 => ok_msg("Done wrapping up.", 340, 30),
            _ => ok_msg("Done.", 200, 20),
        }
    });
    let swarm2 = configure_real_agent(Swarm::new(&["exit 1"]), port2)
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0))
        .with("leg_dollars", json!(50.0))
        .with("context_window_tokens", json!(500_000));
    write_valid_openai_auth(&swarm2);
    swarm2.ended("stalled");

    let resets2 = swarm2.events_named("leg_reset");
    assert_eq!(resets2.len(), 1, "{resets2:?}");
    assert_eq!(resets2[0]["reason"], "completed");
    assert_eq!(
        read(&swarm2.run.join("leg-archives/1/1/summary.md")),
        "dead end summary\n"
    );
    let joined2 = inputs2.lock().expect("i2").join("\n");
    assert!(
        joined2.contains(
            "If your current line of work is complete, call `submit` ONLY if you already have a candidate that passes all package validity checks"
        ),
        "{joined2}"
    );
}

#[test]
fn mid_leg_refusal_resets_repeatedly_from_structured_journal_while_early_or_spoofed_refusal_does_not()
 {
    let mid_leg = Swarm::new(&[r#"
leg_count=0
if [ -f "$ROOT/refusal_legs" ]; then leg_count=$(cat "$ROOT/refusal_legs"); fi
if [ ! -f "toxic.txt" ]; then
    leg_count=$((leg_count + 1))
    echo "$leg_count" > "$ROOT/refusal_legs"
    if [ "$leg_count" -ge 4 ]; then
        exit 0
    fi
    printf "toxic-payload-%s\n" "$leg_count" > "toxic.txt"
    printf "toxic-payload-%s\n" "$leg_count" > "toxic_${leg_count}.txt"
    for t in 1 2 3 4 5; do
        printf '{"event":"tool","command":"step_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"
    done
    printf '{"event":"end","reason":"failed","refused":true,"error":"gave up after 3 refused transcripts: transient turn block"}\n' >> "$session/journal.jsonl"
    echo "agent: gave up after 3 refused transcripts: transient turn block" >&2
    exit 1
fi
cat "$session"/inbox/*-refusal-recovery.md >> "$ROOT/recovery_inbox.log" || exit 61
rm -f "$session"/inbox/*-refusal-recovery.md
cat "toxic_${leg_count}.txt" >> "$ROOT/preserved_work.log" || exit 62
for t in 1 2; do
    printf '{"event":"tool","command":"poisoned_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"
done
printf '{"event":"end","reason":"failed","refused":true,"error":"gave up after 3 refused transcripts: classifier triggered"}\n' >> "$session/journal.jsonl"
echo "agent: gave up after 3 refused transcripts: classifier triggered" >&2
exit 1
"#])
    .allow_restarts()
    .with("minutes", json!(1.5));

    mid_leg.ended("agents_finished");
    let resets = mid_leg.events_named("leg_reset");
    assert_eq!(resets.len(), 3, "{resets:?}");
    for (idx, expected_from) in [1_u64, 2, 3].into_iter().enumerate() {
        assert_eq!(resets[idx]["reason"], "refusal");
        assert_eq!(resets[idx]["from_leg"], expected_from);
        assert_eq!(resets[idx]["leg"], expected_from + 1);
        assert!(
            resets[idx]["diagnosis"]
                .as_str()
                .unwrap_or("")
                .contains("gave up after 3 refused transcripts")
        );
    }
    assert_eq!(
        read(&mid_leg.run.join("leg-archives/1/1/toxic_1.txt")),
        "toxic-payload-1\n"
    );
    assert_eq!(
        read(&mid_leg.run.join("leg-archives/1/2/toxic_2.txt")),
        "toxic-payload-2\n"
    );
    assert_eq!(
        read(&mid_leg.run.join("leg-archives/1/3/toxic_3.txt")),
        "toxic-payload-3\n"
    );
    assert_eq!(
        read(&mid_leg.root.join("preserved_work.log")),
        "toxic-payload-1\ntoxic-payload-2\ntoxic-payload-3\n"
    );
    let inbox_log = read(&mid_leg.root.join("recovery_inbox.log"));
    assert_eq!(
        inbox_log.matches("preserving all files in work/").count(),
        3,
        "{inbox_log:?}"
    );
    let exits = mid_leg.events_named("agent_exit");
    assert_eq!(
        exits.iter().filter(|e| e["then"] == "continue").count(),
        3,
        "{exits:?}"
    );
    assert_eq!(
        exits.iter().filter(|e| e["then"] == "restart").count(),
        3,
        "{exits:?}"
    );
    assert_eq!(mid_leg.events_named("agent_start").len(), 7);

    let early = Swarm::new(&[r#"
for t in 1 2; do
    printf '{"event":"tool","command":"step_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"
done
printf '{"event":"end","reason":"failed","refused":true,"error":"gave up after 3 refused transcripts: turn-1 prompt refusal"}\n' >> "$session/journal.jsonl"
echo "agent: gave up after 3 refused transcripts: turn-1 prompt refusal" >&2
exit 1
"#])
    .allow_restarts()
    .with("minutes", json!(5.0));

    early.ended("agents_ended");
    assert!(early.events_named("leg_reset").is_empty());
    assert_eq!(
        early.events_named("agent_start").len(),
        1,
        "early (<5 tool calls) refusal give-up must fail fast without restart loop"
    );

    let spoofed = Swarm::new(&[r#"
for t in 1 2 3 4 5; do
    printf '{"event":"tool","command":"step_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"
done
echo "agent: gave up after 3 refused transcripts: spoofed stderr without journal end" >&2
exit 1
"#])
    .with("minutes", json!(5.0));

    spoofed.ended("agents_ended");
    assert!(
        spoofed.events_named("leg_reset").is_empty(),
        "stderr text without structured refused journal end must never spoof a refusal leg reset"
    );
}

#[test]
fn seed_freezes_leg_start_baton_under_bwrap_and_blind_catalog_exposes_only_self_settled_json_on_leg_two()
 {
    let seed_vs_observe = Swarm::new(&[
        r#"
count=0
if [ -f "$session/home/starts" ]; then count=$(cat "$session/home/starts"); fi
count=$((count + 1))
echo "$count" > "$session/home/starts"

if [ ! -e "$PACKAGE/seed-rotated" ]; then
    if [ "$count" -eq 1 ]; then
        cp "$SMENOS_BATON/record.json" "$session/home/l1_initial_baton.json"
        await test -e "$PACKAGE/peer-improved"
        cp "$SMENOS_BATON/record.json" "$session/home/l1_mid_baton.json"
        test ! -r "$SMENOS_RUN/record/record.json" || exit 77
        cp "$SMENOS_BATON/answer" "$session/home/l1_mid_answer"
        printf '{"event":"tool","command":"probe","exit":0}\n' >> "$session/journal.jsonl"
        exit 0
    fi
    cp "$session/home/l1_mid_baton.json" l1_mid_baton.json
    cp "$session/home/l1_mid_answer" l1_mid_answer
    touch "$session/home/seed-ready-to-rotate"
    await test -e "$PACKAGE/allow-seed-rotate"
    exit 0
else
    cp "$SMENOS_BATON/record.json" "$session/home/l2_baton.json"
    cp answer "$session/home/l2_seeded_answer"
    touch "$session/home/seed-leg2-checked"
    idle
fi
"#,
        r#"
echo 10 > answer
n=$(submit answer)
await judged "$n"
cp "$SMENOS_BATON/record.json" "$session/home/obs_live_baton.json"
touch "$session/home/peer-done"
idle
"#,
    ])
    .starting_record("50\n")
    .manifest_json(json!({
        "roles": {
            "seeder": "seed",
            "observer": "observe"
        },
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "sandbox": "none",
            "command": JUDGE,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        }
    }))
    .with("sandbox", json!(HOST_SANDBOX))
    .with("minutes", json!(5.0))
    .with(
        "agents",
        json!([
            { "role": "seeder" },
            { "role": "observer" }
        ]),
    );

    let mut child = seed_vs_observe.spawn();
    wait_for("observer updated global record to 10", || {
        seed_vs_observe.run.join("agents/2/home/peer-done").exists()
    });
    let obs_live: Value = serde_json::from_str(&read(
        &seed_vs_observe
            .run
            .join("agents/2/home/obs_live_baton.json"),
    ))
    .expect("obs_live_baton");
    assert_eq!(obs_live["measure"], 10.0);

    seed_vs_observe.public_gate("peer-improved", "");
    wait_for("seeder entered wrap-up turn with frozen baton", || {
        seed_vs_observe
            .run
            .join("agents/1/home/seed-ready-to-rotate")
            .exists()
    });
    seed_vs_observe.public_gate("seed-rotated", "");
    seed_vs_observe.public_gate("allow-seed-rotate", "");
    wait_for(
        "seeder rotated to leg 2 and checked refreshed baton",
        || {
            seed_vs_observe
                .run
                .join("agents/1/home/seed-leg2-checked")
                .exists()
        },
    );

    signal(&child, "TERM");
    exited(&mut child);
    seed_vs_observe.wait_end("interrupted");

    let frozen_mid: Value = serde_json::from_str(&read(
        &seed_vs_observe
            .run
            .join("leg-archives/1/1/l1_mid_baton.json"),
    ))
    .expect("l1_mid_baton");
    assert_eq!(
        frozen_mid["measure"], 50.0,
        "seed /baton must remain frozen at leg-start snapshot mid-leg"
    );
    assert_eq!(
        read(&seed_vs_observe.run.join("leg-archives/1/1/l1_mid_answer")),
        "50\n"
    );
    let refreshed_l2: Value = serde_json::from_str(&read(
        &seed_vs_observe.run.join("agents/1/home/l2_baton.json"),
    ))
    .expect("l2_baton");
    assert_eq!(refreshed_l2["measure"], 10.0);
    assert_eq!(
        read(&seed_vs_observe.run.join("agents/1/home/l2_seeded_answer")),
        "10\n"
    );

    let blind_cat = Swarm::new(&[
        r#"
count=0
if [ -f "$session/home/starts" ]; then count=$(cat "$session/home/starts"); fi
count=$((count + 1))
echo "$count" > "$session/home/starts"

if [ ! -e "$PACKAGE/cat-leg2" ]; then
    if [ "$count" -eq 1 ]; then
        test -z "${SMENOS_BATON:-}" || exit 81
        test ! -e /baton || exit 82
        printf '{"status":"valid","key":"auth/self-finding","feedback":"own_ok"}\n' > poc.json
        n1=$(submit poc.json)
        await judged "$n1"
        printf '{"status":"invalid","code":"bad_self","feedback":"own_bad"}\n' > poc.json
        n2=$(submit poc.json)
        await judged "$n2"
        await test -e "$PACKAGE/peer-cat-done"
        printf '{"event":"tool","command":"audit","exit":0}\n' >> "$session/journal.jsonl"
        exit 0
    fi
    touch "$session/home/cat-ready-rotate"
    await test -e "$PACKAGE/allow-cat-rotate"
    exit 0
else
    test -n "${SMENOS_BATON:-}" && test -d "$SMENOS_BATON" || exit 83
    ls -A "$SMENOS_BATON" | sort > "$session/home/l2_baton_ls"
    if ls "$SMENOS_RUN" > "$session/home/l2_run_raw" 2>/dev/null; then
        sort "$session/home/l2_run_raw" > "$session/home/l2_run_ls"
    else
        printf 'denied\n' > "$session/home/l2_run_ls"
    fi
    test ! -r "$SMENOS_RUN/catalog" || exit 84
    cp "$SMENOS_BATON/self_settled.json" "$session/home/l2_self_settled.json"
    cp "$session/task.md" "$session/home/l2_task.md"
    touch "$session/home/cat-leg2-verified"
    idle
fi
"#,
        r#"
printf '{"status":"valid","key":"peer/secret-finding","feedback":"peer_ok"}\n' > poc.json
n1=$(submit poc.json)
await judged "$n1"
printf '{"status":"invalid","code":"bad_peer","feedback":"peer_bad"}\n' > poc.json
n2=$(submit poc.json)
await judged "$n2"
touch "$session/home/peer-cat-done-host"
idle
"#,
    ])
    .manifest_json(json!({
        "roles": {
            "blind_hunter": "blind",
            "peer_observer": "observe"
        },
        "objective": { "kind": "catalog" },
        "judge": {
            "sandbox": "none",
            "command": "cat poc.json",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        }
    }))
    .with("sandbox", json!(HOST_SANDBOX))
    .with("minutes", json!(5.0))
    .with(
        "agents",
        json!([
            { "role": "blind_hunter" },
            { "role": "peer_observer" }
        ]),
    );

    let mut cat_child = blind_cat.spawn();
    wait_for("peer catalog entries settled", || {
        blind_cat
            .run
            .join("agents/2/home/peer-cat-done-host")
            .exists()
    });
    blind_cat.public_gate("peer-cat-done", "");
    wait_for("blind hunter ready to rotate to leg 2", || {
        blind_cat
            .run
            .join("agents/1/home/cat-ready-rotate")
            .exists()
    });
    blind_cat.public_gate("cat-leg2", "");
    blind_cat.public_gate("allow-cat-rotate", "");
    wait_for("blind hunter leg 2 verified self_settled.json", || {
        blind_cat
            .run
            .join("agents/1/home/cat-leg2-verified")
            .exists()
    });

    signal(&cat_child, "TERM");
    exited(&mut cat_child);
    blind_cat.wait_end("interrupted");

    assert_eq!(
        read(&blind_cat.run.join("agents/1/home/l2_baton_ls")),
        "self_settled.json\n"
    );
    assert_eq!(
        read(&blind_cat.run.join("agents/1/home/l2_run_ls")),
        if cfg!(target_os = "macos") {
            "denied\n"
        } else {
            "agents\nbin\nsubmit\n"
        }
    );
    let self_settled_raw = read(&blind_cat.run.join("agents/1/home/l2_self_settled.json"));
    assert!(!self_settled_raw.contains("peer/secret-finding"));
    assert!(!self_settled_raw.contains("bad_peer"));
    assert!(!self_settled_raw.contains("bad_self"));
    let self_settled: Value =
        serde_json::from_str(&self_settled_raw).expect("parse self_settled.json");
    let arr = self_settled.as_array().expect("self_settled array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["key"], "auth/self-finding");
    assert!(arr[0].get("id").is_none(), "{arr:?}");
    let l2_task = read(&blind_cat.run.join("agents/1/home/l2_task.md"));
    assert!(l2_task.contains("self_settled.json"), "{l2_task}");
}

#[test]
fn extend_stall_dollars_updates_live_supervisor_persists_config_and_check_rejects_single_direction_blind()
 {
    let bad_blind = Swarm::new(&["exit 1"]).with("baton", json!("blind"));
    bad_blind.config_write();
    let check_out = bad_blind
        .command("check")
        .output()
        .expect("run smenos check on single-direction blind");
    assert!(!check_out.status.success());
    let check_err = String::from_utf8_lossy(&check_out.stderr);
    assert!(
        check_err.contains("\"blind\" slots are unsupported on single-direction objectives"),
        "{check_err}"
    );

    let swarm = Swarm::new(&[
        r#"
touch "$ROOT/a1-ready"
if [ ! -e "$ROOT/spent-450" ]; then
    await test -e "$ROOT/spend-450"
    touch "$ROOT/spent-450"
    printf '{"event":"model","at":%s,"input_tokens":4500000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
fi
await test -e "$ROOT/spend-200"
printf '{"event":"model","at":%s,"input_tokens":2000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
idle
"#,
        "idle",
    ])
    .with("context_window_tokens", json!(20_000_000))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(20.0))
    .with("leg_dollars", json!(2.0))
    .with("stall_dollars", json!(4.0));

    let child = swarm.spawn();
    wait_for("agent 1 ready and control socket bound", || {
        swarm.root.join("a1-ready").exists() && swarm.run.join("control.sock").exists()
    });

    let low_err = swarm.refuses("extend", &["--stall-dollars", "4.0"]);
    assert!(low_err.contains("greater than"), "{low_err}");

    let ext_out = swarm
        .command("extend")
        .args(["--stall-dollars", "6.0"])
        .output()
        .expect("extend stall-dollars to 6.0");
    assert!(
        ext_out.status.success(),
        "{}",
        String::from_utf8_lossy(&ext_out.stderr)
    );
    let ext_stdout = String::from_utf8_lossy(&ext_out.stdout);
    assert!(ext_stdout.contains("stall $6.00"), "{ext_stdout}");

    let persisted: Value =
        serde_json::from_str(&read(&swarm.run.join("config.json"))).expect("persisted config");
    assert_eq!(persisted["stall_dollars"], json!(6.0));
    let extended_evs = swarm.events_named("run_extended");
    assert_eq!(extended_evs.len(), 1);
    assert_eq!(extended_evs[0]["stall_dollars"], json!(6.0));

    std::fs::write(swarm.root.join("spend-450"), "").expect("release 4.50 spend");
    wait_for(
        "spent $4.50 without stalling under raised $6.00 cap",
        || {
            swarm.root.join("spent-450").exists()
                && swarm.status().contains("\nspend\t$4.50 / $20.00\n")
        },
    );
    assert!(swarm.status().starts_with("run\trunning\n"));

    std::fs::write(swarm.root.join("spend-200"), "").expect("release 2.00 spend");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "stalled");

    let unconfigured_stall = Swarm::new(&[
        r#"
if [ -e "$ROOT/u-spent-700" ]; then idle; fi
touch "$ROOT/u-ready"
await test -e "$ROOT/u-spend-700"
printf '{"event":"model","at":%s,"input_tokens":7000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
touch "$ROOT/u-spent-700"
idle
"#,
        "idle",
    ])
    .with("context_window_tokens", json!(20_000_000))
    .with("minutes", json!(1.0))
    .with("budget_dollars", json!(20.0))
    .with("leg_dollars", json!(3.0));
    let mut u_child = unconfigured_stall.spawn();
    wait_for("u-ready", || {
        unconfigured_stall.root.join("u-ready").exists()
            && unconfigured_stall.run.join("control.sock").exists()
    });
    let below_agents_leg = unconfigured_stall.refuses("extend", &["--stall-dollars", "5.0"]);
    assert!(
        below_agents_leg.contains("below agents * leg_dollars"),
        "{below_agents_leg}"
    );
    std::fs::write(unconfigured_stall.root.join("u-spend-700"), "").expect("release 7.00 spend");
    wait_for("u-spent-700 metered", || {
        unconfigured_stall.root.join("u-spent-700").exists()
            && unconfigured_stall
                .status()
                .contains("\nspend\t$7.00 / $20.00\n")
    });
    let already_exceeded = unconfigured_stall.refuses("extend", &["--stall-dollars", "6.5"]);
    assert!(
        already_exceeded.contains("must exceed current spend since last baton move"),
        "{already_exceeded}"
    );
    let ok_set = unconfigured_stall
        .command("extend")
        .args(["--stall-dollars", "9.0"])
        .output()
        .expect("set stall_dollars to 9.0");
    assert!(ok_set.status.success());
    let live_status_text = unconfigured_stall.status();
    assert!(
        live_status_text.contains("\nstall_dollars\t$9.00\n"),
        "{live_status_text}"
    );
    let live_status_json: Value = serde_json::from_slice(
        &unconfigured_stall
            .command("status")
            .arg("--json")
            .output()
            .expect("status --json")
            .stdout,
    )
    .expect("parse status --json");
    assert_eq!(live_status_json["stall_dollars"], json!(9.0));
    signal(&u_child, "TERM");
    exited(&mut u_child);
    unconfigured_stall.wait_end("interrupted");
}

fn single_dir_slot_ref_manifest(check_every_turns: u64, cmd: &str) -> Value {
    json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": { "sandbox": "none", "command": JUDGE, "time_limit_seconds": 30, "memory_bytes": 67108864 },
        "referee": {
            "command": cmd,
            "scope": "slot",
            "check_every_turns": check_every_turns,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 134_217_728
        }
    })
}

#[test]
fn work_scan_blocks_symlink_escape_caps_archive_files_and_survives_deep_oversized_paths() {
    let swarm = Swarm::new(&[r#"
leg=1
if [ -f "$ROOT/seen_legs" ]; then leg=$(( $(cat "$ROOT/seen_legs") + 1 )); fi
echo "$leg" > "$ROOT/seen_legs"
if [ "$leg" -ge 2 ]; then touch "$ROOT/leg2_alive"; idle; fi
printf 'plan-ok\n' > PLAN.md
ln -s ../.. escape_run_dir
ln -s ../../config.json escape_cfg.md
for i in $(seq 1 75); do printf 'note-%s\n' "$i" > "note_${i}.txt"; done
python3 -c 'import os; o=os.getcwd(); s="d"*200; [os.mkdir(s) or os.chdir(s) for _ in range(18)]; open("too_deep.md","w").write("x\n"); os.chdir(o)'
printf 'notes-ok\n' > NOTES.md
printf '{"event":"model","at":%s,"input_tokens":100000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
for t in 1 2 3 4; do printf '{"event":"tool","command":"step_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
touch "$ROOT/ready_for_ref"
await test -e "$ROOT/after_ref"
printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
idle
"#])
    .manifest_json(single_dir_slot_ref_manifest(
        4,
        "python3 -c 'import json, os, pathlib, sys; d = sys.stdin.read(); (pathlib.Path(os.environ[\"SMENOS_REFEREE_STATE\"]) / \"seen.json\").write_text(d); print(json.dumps({\"actions\": []}))'",
    ))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(20.0))
    .with("leg_dollars", json!(0.5))
    .with("context_window_tokens", json!(5_000_000));

    let mut child = swarm.spawn();
    wait_for(
        "slot referee check completed on workspace with symlinks and deep paths",
        || {
            swarm.root.join("ready_for_ref").exists()
                && !swarm.events_named("referee_check").is_empty()
        },
    );
    let seen_raw = read(&swarm.run.join("referee-state/slot-1/seen.json"));
    assert!(
        seen_raw.contains("NOTES.md") && !seen_raw.contains("config.json"),
        "{seen_raw}"
    );
    assert!(
        !seen_raw.contains("escape_") && !seen_raw.contains("too_deep.md"),
        "{seen_raw}"
    );

    std::fs::write(swarm.root.join("after_ref"), "").expect("release leg_budget reset");
    wait_for("leg 2 started without supervisor crash", || {
        swarm.root.join("leg2_alive").exists()
    });
    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let archive_dir = swarm.run.join("leg-archives/1/1");
    assert_eq!(read(&archive_dir.join("NOTES.md")), "notes-ok\n");
    assert_eq!(read(&archive_dir.join("PLAN.md")), "plan-ok\n");
    assert!(
        !archive_dir.join("escape_cfg.md").exists() && !archive_dir.join("escape_run_dir").exists()
    );
    let archived_count = std::fs::read_dir(&archive_dir)
        .expect("read archive dir")
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_file()))
        .count();
    assert_eq!(archived_count, 64);
}

#[test]
fn converged_trivial_completed_legs_and_zero_tool_paid_turns_quiesce_and_steering_cancels_exit_wrap_up()
 {
    use std::sync::{Arc, Mutex};

    let trivial_worker = r#"
count=0
if [ -f "$session/home/turns" ]; then count=$(cat "$session/home/turns"); fi
count=$((count + 1))
echo "$count" > "$session/home/turns"
if [ "$count" -eq 1 ]; then printf '{"event":"tool","command":"ls /baton","exit":0}\n' >> "$session/journal.jsonl"; fi
exit 0
"#;
    let converged = Swarm::new(&[trivial_worker, trivial_worker])
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0));
    converged.ended("stalled");
    let resets = converged.events_named("leg_reset");
    assert_eq!(resets.len(), 4, "{resets:?}");
    assert!(resets.iter().all(|r| r["reason"] == "completed"));

    let zero_tool_paid = Swarm::new(&[
        r#"
printf '{"event":"model","at":%s,"input_tokens":500,"cached_input_tokens":0,"output_tokens":50}\n' "$(date +%s)" >> "$session/journal.jsonl"
for f in "$session"/inbox/*wrap-up*.md; do [ -e "$f" ] && echo bad > "$ROOT/zero_tool_got_wrap_up"; done
exit 0
"#,
        trivial_worker,
    ])
    .with("minutes", json!(5.0))
    .with("budget_dollars", json!(50.0))
    .with("prices", json!({ "input": 10.0, "cached_input": 1.0, "output": 10.0 }));
    zero_tool_paid.ended("stalled");
    assert!(!zero_tool_paid.root.join("zero_tool_got_wrap_up").exists());
    assert!(
        zero_tool_paid
            .events_named("leg_reset")
            .iter()
            .all(|r| r["agent"] != 1)
    );

    let turn_idx = Arc::new(Mutex::new(0_usize));
    let seen_steer = Arc::new(Mutex::new(Vec::<String>::new()));
    let t_bg = Arc::clone(&turn_idx);
    let s_bg = Arc::clone(&seen_steer);
    let (port, _) = spawn_concurrent_mock_model_server(move |body, _| {
        s_bg.lock().expect("steer").push(body["input"].to_string());
        let mut g = t_bg.lock().expect("t");
        *g += 1;
        match *g {
            1 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage("s_c1", "printf 'v1\\n' > notes.txt", 100, 20),
            ),
            2 => (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Pausing.", 120, 20),
            ),
            3 => (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Answering steering.", 150, 25),
            ),
            _ => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "s_hold",
                    "test -f notes.txt && touch ../home/survived_steering_reply && mkfifo \"$TMPDIR/hold_b9\" 2>/dev/null || mkfifo /tmp/hold_b9; read -r _ < \"${TMPDIR:-/tmp}/hold_b9\"",
                    160,
                    20,
                ),
            ),
        }
    });
    let steered = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with_continue_wait(Some(30))
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0));
    write_valid_openai_auth(&steered);
    let mut s_child = steered.spawn();
    wait_for("turn 1 exited into WaitingContinue backoff", || {
        steered.events_named("agent_exit").len() == 1
    });
    assert!(
        steered
            .command("modify")
            .args(["1", "--message", "OPERATOR_QUESTION_NO_ROTATE"])
            .output()
            .expect("mod")
            .status
            .success()
    );
    wait_for("text reply after steering exited without rotating", || {
        steered.events_named("agent_exit").len() == 2
    });
    assert!(steered.events_named("leg_reset").is_empty());
    assert!(
        steered
            .command("modify")
            .args(["1", "--message", "CONTINUE_SAME_SESSION"])
            .output()
            .expect("mod2")
            .status
            .success()
    );
    wait_for("same session work/notes.txt survived", || {
        steered
            .run
            .join("agents/1/home/survived_steering_reply")
            .exists()
    });
    signal(&s_child, "TERM");
    exited(&mut s_child);
    steered.wait_end("interrupted");
    let third_req = &seen_steer.lock().expect("steer")[2];
    assert!(
        third_req.contains("OPERATOR_QUESTION_NO_ROTATE"),
        "{third_req}"
    );
    assert!(
        !third_req.contains("Exiting without tool calls on this turn will cleanly rotate"),
        "{third_req}"
    );
}

#[test]
fn anthropic_defaults_scope_by_model_and_modify_updates_them() {
    let (ant_port, _) = spawn_concurrent_mock_model_server(|_, _| {
        let payload = json!({
            "id": "msg_ok", "type": "message", "role": "assistant",
            "content": [{ "type": "text", "text": "ok" }],
            "stop_reason": "end_turn", "usage": { "input_tokens": 100, "output_tokens": 30 }
        })
        .to_string();
        (200, "application/json", payload)
    });

    let ant_swarm = Swarm::new(&[
        r#"touch "$ROOT/a1_ready"; idle"#,
        r#"touch "$ROOT/a2_ready"; idle"#,
    ])
    .with("provider", json!("openai-responses"))
    .with("model", json!("unused-openai-top"))
    .with("minutes", json!(2.0))
    .with("budget_dollars", json!(50.0))
    .with("agents", json!([
        { "name": "opus46", "provider": "anthropic", "model": "claude-opus-4-6", "api_base": format!("http://127.0.0.1:{ant_port}/v1"), "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 } },
        { "name": "haiku45", "provider": "anthropic", "model": "claude-haiku-4-5-20251001", "api_base": format!("http://127.0.0.1:{ant_port}/v1"), "prices": { "input": 1.0, "cached_input": 0.1, "output": 5.0 } }
    ]));
    let _ = std::fs::remove_dir_all(ant_swarm.root.join("smenos-config/accounts/openai"));
    ant_swarm.add_account(
        "anthropic",
        r#"{"provider":"anthropic","api_key":"sk-ant-test-key"}"#,
    );

    let mut ant_child = ant_swarm.spawn();
    wait_for("anthropic agents started without openai auth", || {
        ant_swarm.root.join("a1_ready").exists() && ant_swarm.root.join("a2_ready").exists()
    });
    let cfg_opus: Value =
        serde_json::from_str(&read(&ant_swarm.run.join("agents/1/config.json"))).expect("cfg1");
    let cfg_haiku: Value =
        serde_json::from_str(&read(&ant_swarm.run.join("agents/2/config.json"))).expect("cfg2");
    assert_eq!(
        (
            &cfg_opus["context_window_tokens"],
            &cfg_opus["max_output_tokens"]
        ),
        (&json!(960_000), &json!(128_000))
    );
    assert_eq!(
        (
            &cfg_haiku["context_window_tokens"],
            &cfg_haiku["max_output_tokens"]
        ),
        (&json!(200_000), &json!(64_000))
    );

    assert!(
        ant_swarm
            .command("modify")
            .args(["1", "--model", "claude-sonnet-4-5"])
            .output()
            .expect("mod")
            .status
            .success()
    );
    let cfg_s45: Value =
        serde_json::from_str(&read(&ant_swarm.run.join("agents/1/config.json"))).expect("cfg1_mod");
    assert_eq!(
        (
            &cfg_s45["context_window_tokens"],
            &cfg_s45["max_output_tokens"]
        ),
        (&json!(200_000), &json!(64_000))
    );

    signal(&ant_child, "TERM");
    exited(&mut ant_child);
    ant_swarm.wait_end("interrupted");
}

#[test]
fn continue_preserves_frozen_seed_baton_and_deferred_waiting_cap_and_ranked_blind_self_settled() {
    let part_swarm = Swarm::new(&[
        r#"
if [ ! -e "$PACKAGE/part2_go" ]; then
    cp "$SMENOS_BATON/record.json" "$session/home/p1_seed_baton.json"
    touch "$session/home/a1_p1_ready"
    idle
else
    cp "$SMENOS_BATON/record.json" "$session/home/p2_seed_baton.json"
    touch "$session/home/a1_p2_checked"
    idle
fi
"#,
        r#"
if [ -e "$PACKAGE/part2_go" ]; then touch "$session/home/a2_leg2_started_in_part2"; idle; fi
if [ ! -f "draft.txt" ]; then
    echo 10 > answer; n1=$(submit answer); await judged "$n1"
    printf 'hold sub2 5\n' > answer; submit answer > /dev/null
    await test -e "$PACKAGE/started-sub2"
    printf 'kept-before-poison\n' > draft.txt
    for t in 1 2 3 4 5; do printf '{"event":"tool","command":"r_%s","exit":0}\n' "$t" >> "$session/journal.jsonl"; done
    printf '{"event":"end","reason":"failed","refused":true,"error":"gave up after 3 refused transcripts: transient block"}\n' >> "$session/journal.jsonl"
    trap - EXIT
    exit 1
fi
test "$(cat draft.txt)" = "kept-before-poison" || exit 63
printf '{"event":"tool","command":"r_poison","exit":0}\n' >> "$session/journal.jsonl"
printf '{"event":"end","reason":"failed","refused":true,"error":"gave up after 3 refused transcripts: mid-leg block"}\n' >> "$session/journal.jsonl"
trap - EXIT
exit 1
"#,
    ])
    .starting_record("50\n")
    .manifest_json(json!({
        "roles": { "seeder": "seed", "observer": "observe" },
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": { "sandbox": "none", "command": JUDGE, "time_limit_seconds": 30, "memory_bytes": 67108864 }
    }))
    .with("sandbox", json!(HOST_SANDBOX))
    .with("minutes", json!(5.0))
    .with("budget_dollars", json!(50.0))
    .with("agents", json!([{ "role": "seeder" }, { "role": "observer" }]));
    std::fs::create_dir_all(part_swarm.package.join("public")).expect("create public dir");

    let p1_child = part_swarm.spawn();
    wait_for(
        "agent 1 ready and agent 2 waiting on refusal cap reset",
        || {
            part_swarm.run.join("agents/1/home/a1_p1_ready").exists()
                && !part_swarm.events_named("agent_waiting_cap").is_empty()
        },
    );
    assert_eq!(
        part_swarm.events_named("agent_waiting_cap")[0]["reason"],
        "refusal"
    );
    assert!(
        part_swarm
            .command("stop")
            .output()
            .expect("stop")
            .status
            .success()
    );
    std::fs::write(part_swarm.package.join("open-sub2"), "").expect("release sub2");
    assert!(finished(p1_child).status.success());
    assert!(part_swarm.run.join("leg-baton/1/record.json").is_file());
    assert!(part_swarm.events_named("leg_reset").is_empty());

    part_swarm.public_gate("part2_go", "");
    let mut p2_child = part_swarm.start("continue");
    wait_for(
        "part 2 preserved seed baton and completed deferred refusal reset",
        || {
            part_swarm.run.join("agents/1/home/a1_p2_checked").exists()
                && part_swarm
                    .run
                    .join("agents/2/home/a2_leg2_started_in_part2")
                    .exists()
        },
    );
    signal(&p2_child, "TERM");
    exited(&mut p2_child);
    wait_for("part 2 end event", || {
        part_swarm.events_named("end").len() == 2
    });
    assert_eq!(part_swarm.events_named("end")[1]["reason"], "interrupted");

    let p2_seed: Value = serde_json::from_str(&read(
        &part_swarm.run.join("agents/1/home/p2_seed_baton.json"),
    ))
    .expect("p2_seed");
    assert_eq!(p2_seed["measure"], 50.0);
    let resets = part_swarm.events_named("leg_reset");
    assert_eq!(
        (resets.len(), &resets[0]["agent"], &resets[0]["reason"]),
        (1, &json!(2), &json!("refusal"))
    );

    let ranked_blind = Swarm::new(&[r#"
if [ ! -e "$PACKAGE/rb_leg2" ]; then
    count=0; if [ -f "$session/home/starts" ]; then count=$(cat "$session/home/starts"); fi
    count=$((count + 1)); echo "$count" > "$session/home/starts"
    if [ "$count" -eq 1 ]; then
        printf '{"status":"valid","key":"alg/fast","score":7.5,"feedback":"ok"}\n' > poc.json
        s1=$(submit poc.json); await judged "$s1"
        printf '{"event":"tool","command":"work","exit":0}\n' >> "$session/journal.jsonl"
        exit 0
    fi
    touch "$session/home/rb_wrap_ready"
    await test -e "$PACKAGE/rb_allow_rotate"
    exit 0
fi
cp "$SMENOS_BATON/self_settled.json" "$session/home/rb_self_settled.json"
cp "$session/task.md" "$session/home/rb_task.md"
touch "$session/home/rb_done"
idle
"#])
    .manifest_json(json!({
        "roles": { "hunter": "blind" },
        "objective": { "kind": "catalog", "rank": { "direction": "higher", "min_delta": 0.5 } },
        "judge": { "sandbox": "none", "command": "cat poc.json", "time_limit_seconds": 30, "memory_bytes": 67108864 }
    }))
    .with("sandbox", json!(HOST_SANDBOX))
    .with("minutes", json!(5.0));
    let mut rb_child = ranked_blind.spawn();
    wait_for("ranked blind ready to rotate", || {
        ranked_blind
            .run
            .join("agents/1/home/rb_wrap_ready")
            .exists()
    });
    ranked_blind.public_gate("rb_leg2", "");
    ranked_blind.public_gate("rb_allow_rotate", "");
    wait_for("ranked blind leg 2 wrote self_settled with score", || {
        ranked_blind.run.join("agents/1/home/rb_done").exists()
    });
    signal(&rb_child, "TERM");
    exited(&mut rb_child);
    ranked_blind.wait_end("interrupted");
    let rb_entries: Value = serde_json::from_str(&read(
        &ranked_blind.run.join("agents/1/home/rb_self_settled.json"),
    ))
    .expect("rb");
    assert_eq!(rb_entries, json!([{ "key": "alg/fast", "score": 7.5 }]));
    assert!(
        read(&ranked_blind.run.join("agents/1/home/rb_task.md"))
            .contains("achieves a higher score")
    );
}

#[test]
fn mid_leg_refusal_recovery_preserves_work_up_to_six_times_then_escalates_and_resets_counter() {
    let swarm = Swarm::new(&[r#"
start_num=0
if [ -f "$ROOT/starts" ]; then start_num=$(cat "$ROOT/starts"); fi
start_num=$((start_num + 1))
echo "$start_num" > "$ROOT/starts"

if [ "$start_num" -le 7 ]; then
    if [ "$start_num" -gt 1 ]; then
        test -f notes.txt || exit 71
        cat "$session"/inbox/*-refusal-recovery.md >> "$ROOT/inbox_all.log" || exit 72
        rm -f "$session"/inbox/*-refusal-recovery.md
    fi
    printf "step-%s\n" "$start_num" >> notes.txt
    n_tools=3
    if [ "$start_num" -eq 1 ]; then n_tools=5; fi
    t=1
    while [ "$t" -le "$n_tools" ]; do
        printf '{"event":"tool","command":"s%s_t%s","exit":0}\n' "$start_num" "$t" >> "$session/journal.jsonl"
        t=$((t + 1))
    done
    printf '{"event":"end","reason":"failed","refused":true,"error":"gave up after 3 refused transcripts: cap test %s"}\n' "$start_num" >> "$session/journal.jsonl"
    echo "agent: gave up after 3 refused transcripts: cap test $start_num" >&2
    exit 1
fi

if [ "$start_num" -eq 8 ]; then
    test ! -e notes.txt || exit 73
    printf "leg2-work\n" > leg2.txt
    for t in 1 2 3 4 5; do
        printf '{"event":"tool","command":"l2_t%s","exit":0}\n' "$t" >> "$session/journal.jsonl"
    done
    printf '{"event":"end","reason":"failed","refused":true,"error":"gave up after 3 refused transcripts: leg2 recovery"}\n' >> "$session/journal.jsonl"
    echo "agent: gave up after 3 refused transcripts: leg2 recovery" >&2
    exit 1
fi

test -f leg2.txt || exit 74
cat leg2.txt > "$ROOT/leg2_preserved.txt"
cat "$session"/inbox/*-refusal-recovery.md >> "$ROOT/inbox_all.log" || exit 75
exit 0
"#])
    .allow_restarts()
    .with("minutes", json!(1.5));

    swarm.ended("agents_finished");
    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 1, "{resets:?}");
    assert_eq!(resets[0]["reason"], "refusal");
    assert_eq!(resets[0]["from_leg"], 1);
    assert_eq!(resets[0]["leg"], 2);
    assert!(
        resets[0]["diagnosis"]
            .as_str()
            .unwrap_or("")
            .contains("cap test 7")
    );
    assert_eq!(
        read(&swarm.run.join("leg-archives/1/1/notes.txt")),
        "step-1\nstep-2\nstep-3\nstep-4\nstep-5\nstep-6\nstep-7\n"
    );
    assert_eq!(read(&swarm.root.join("leg2_preserved.txt")), "leg2-work\n");
    let inbox_all = read(&swarm.root.join("inbox_all.log"));
    assert_eq!(
        inbox_all.matches("preserving all files in work/").count(),
        7,
        "{inbox_all:?}"
    );
    let exits = swarm.events_named("agent_exit");
    assert_eq!(
        exits.iter().filter(|e| e["then"] == "continue").count(),
        7,
        "{exits:?}"
    );
    assert_eq!(
        exits.iter().filter(|e| e["then"] == "restart").count(),
        1,
        "{exits:?}"
    );
    assert_eq!(swarm.events_named("agent_start").len(), 9);
}
