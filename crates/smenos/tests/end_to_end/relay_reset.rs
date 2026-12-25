use super::*;

#[test]
fn leg_scoped_auto_replace_and_cross_reset_inflight_isolation() {
    let auto_swarm = Swarm::new(&[r#"
echo "hold g1 10" > answer
submit answer >> nums
await test -e "$PACKAGE/started-g1"
echo 8 > answer
submit answer >> nums
echo 6 > answer
submit answer >> nums
echo 2 > answer
submit answer >> nums
touch ready_release
await judged 4
results > listing
exit 1
"#])
    .with("sandbox", json!("bwrap"))
    .judge_concurrency(1)
    .judge_json(json!({
        "sandbox": "none",
        "command": JUDGE,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    let auto_child = auto_swarm.spawn();
    wait_for("agent queued rapid drafts", || {
        auto_swarm.work(1, "ready_release").exists()
    });
    std::fs::write(auto_swarm.package.join("open-g1"), "").expect("release g1");
    finished(auto_child);
    assert_eq!(auto_swarm.end()["reason"], "agents_ended");
    assert_eq!(read(&auto_swarm.work(1, "nums")), "1\n2\n3\n4\n");
    assert_eq!(auto_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(auto_swarm.result("1", 2)["verdict"], "retracted");
    assert_eq!(auto_swarm.result("1", 2)["replaced_by"], 3);
    assert_eq!(auto_swarm.result("1", 3)["verdict"], "retracted");
    assert_eq!(auto_swarm.result("1", 3)["replaced_by"], 4);
    assert_eq!(auto_swarm.result("1", 4)["verdict"], "valid");
    assert_eq!(auto_swarm.result("1", 4)["measure"], 2.0);

    let reset_judge = r#"
n=$(cat answer)
case "$n" in
    hold\ *)
        set -f
        set -- $n
        touch "$PACKAGE/started-$2"
        [ -d "$PACKAGE/public" ] && touch "$PACKAGE/public/started-$2"
        until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done
        echo "{\"status\":\"valid\",\"score\":$3,\"feedback\":\"LEG1_SECRET_NOTES\"}"
        ;;
    refute\ *)
        set -f
        set -- $n
        echo "{\"status\":\"valid\",\"score\":15,\"feedback\":\"refuted\",\"withdraws\":$2}"
        ;;
    *)
        echo "{\"status\":\"valid\",\"score\":$n,\"feedback\":\"LEG_NOTES\"}"
        ;;
esac
"#;
    let reset_swarm = Swarm::new(&[
        r#"
if [ -e "$PACKAGE/part3-leg3" ]; then
    echo 1 > answer
    n=$(submit answer)
    echo "$n" > leg3_num
    await judged "$n"
    results > leg3_listing
    exit 1
elif [ -e "$PACKAGE/part2-continue" ]; then
    echo 4 > answer
    n=$(submit answer)
    echo "$n" > leg2_cont_num
    await judged "$n"
    results > leg2_cont_listing
    exit 1
elif [ ! -e "$PACKAGE/leg2-active" ]; then
    await test -e "$PACKAGE/a2-done"
    echo "hold leg1 3" > answer
    submit answer > leg1_num
    await test -e "$PACKAGE/started-leg1"
    touch ready_for_replace
    idle
else
    await test -e "$PACKAGE/leg1-settled"
    ls "$session/inbox" > leg2_inbox_before
    cp "$SMENOS_RUN/record/record.json" leg2_seen_record.json
    test ! -e "$SMENOS_RUN/bin/retract" || echo LEAK_RETRACT > retract_bin_leak
    echo 5 > answer
    n=$(submit answer)
    echo "$n" > leg2_num
    await judged "$n"
    await test -e "$PACKAGE/leg1-withdrawn"
    ls "$session/inbox" > leg2_inbox_after
    cat "$session"/inbox/*-result-1.md > leg2_inbox_verdict
    results > leg2_listing
    exit 1
fi
"#,
        r#"
if [ -e "$PACKAGE/part2-continue" ]; then
    exit 1
fi
echo 20 > answer
n=$(submit answer)
echo "$n" > a2_num
await judged "$n"
touch a2_done_marker
await test -e "$PACKAGE/withdraw-leg1"
echo "refute [2]" > answer
w=$(submit answer)
await judged "$w"
touch a2_withdrew_marker
idle
"#,
    ])
    .with("sandbox", json!("bwrap"))
    .judge_concurrency(2)
    .judge_json(json!({
        "sandbox": "none",
        "command": reset_judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));

    let mut rchild = reset_swarm.spawn();
    wait_for("agent 2 judged", || {
        reset_swarm.work(2, "a2_done_marker").exists()
    });
    reset_swarm.public_gate("a2-done", "");
    wait_for("agent 1 leg 1 in-flight judging", || {
        reset_swarm.work(1, "ready_for_replace").exists()
            && reset_swarm.package.join("started-leg1").exists()
    });
    assert_eq!(read(&reset_swarm.work(1, "leg1_num")), "1\n");
    assert_eq!(read(&reset_swarm.work(2, "a2_num")), "1\n");

    reset_swarm.public_gate("leg2-active", "");
    let rep_out = reset_swarm
        .command("replace")
        .arg("1")
        .output()
        .expect("live replace agent 1");
    assert!(
        rep_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_out.stderr)
    );
    let rep_events = reset_swarm.events_named("agent_replaced");
    assert_eq!(rep_events.len(), 1);
    assert_eq!(rep_events[0]["leg"], 2);

    std::fs::write(reset_swarm.package.join("open-leg1"), "").expect("release leg 1 judge");
    wait_for("leg 1 global submission 2 settled on host", || {
        reset_swarm.run.join("results/1/2.json").exists()
    });
    reset_swarm.public_gate("leg1-settled", "");
    wait_for("leg 2 checked record before withdrawal", || {
        reset_swarm.work(1, "leg2_num").exists()
    });
    reset_swarm.public_gate("withdraw-leg1", "");
    wait_for("agent 2 withdrew leg 1 result", || {
        reset_swarm.work(2, "a2_withdrew_marker").exists()
    });
    reset_swarm.public_gate("leg1-withdrawn", "");
    wait_for("agent 1 leg 2 exited", || {
        reset_swarm
            .events_named("agent_exit")
            .iter()
            .any(|event| event["agent"] == 1)
    });
    signal(&rchild, "TERM");
    exited(&mut rchild);
    reset_swarm.wait_end("interrupted");

    let r_leg1 = reset_swarm.result("1", 2);
    assert_eq!(r_leg1["verdict"], "valid", "{r_leg1}");
    assert_eq!(r_leg1["withdrawn_by"], 4, "{r_leg1}");
    assert_eq!(r_leg1["leg"], 1, "{r_leg1}");
    assert_eq!(r_leg1["leg_number"], 1, "{r_leg1}");
    assert_eq!(r_leg1["measure"], 3.0, "{r_leg1}");

    let r_leg2 = reset_swarm.result("1", 3);
    assert_eq!(r_leg2["verdict"], "valid", "{r_leg2}");
    assert_eq!(r_leg2["leg"], 2, "{r_leg2}");
    assert_eq!(r_leg2["leg_number"], 1, "{r_leg2}");
    assert_eq!(r_leg2["measure"], 5.0, "{r_leg2}");

    let seen_rec: Value =
        serde_json::from_str(&read(&reset_swarm.work(1, "leg2_seen_record.json")))
            .expect("leg2 seen record.json");
    assert_eq!(seen_rec, json!({ "id": 2, "measure": 3.0 }));
    assert_eq!(read(&reset_swarm.work(1, "leg2_inbox_before")), "");
    assert!(!reset_swarm.work(1, "retract_bin_leak").exists());
    assert_eq!(read(&reset_swarm.work(1, "leg2_num")), "1\n");
    let inbox_after = read(&reset_swarm.work(1, "leg2_inbox_after"));
    assert!(
        !inbox_after.contains("withdrawn"),
        "leg 1 withdrawal must not deliver into leg 2 inbox: {inbox_after}"
    );
    let leg2_verdict = read(&reset_swarm.work(1, "leg2_inbox_verdict"));
    assert!(
        leg2_verdict.contains("Submission 1 is valid: measure 5. Feedback: \"LEG_NOTES\"")
            && !leg2_verdict.contains("LEG1_SECRET_NOTES"),
        "{leg2_verdict}"
    );
    assert_eq!(
        read(&reset_swarm.work(1, "leg2_listing")),
        "number\tverdict\tmeasure\trecord\tfeedback\n\
         1\tvalid\t5\trecord\t\"LEG_NOTES\"\n"
    );

    reset_swarm.public_gate("part2-continue", "");
    reset_swarm.continued("agents_ended");
    assert_eq!(read(&reset_swarm.work(1, "leg2_cont_num")), "2\n");
    assert_eq!(
        read(&reset_swarm.work(1, "leg2_cont_listing")),
        "number\tverdict\tmeasure\trecord\tfeedback\n\
         2\tvalid\t4\trecord\t\"LEG_NOTES\"\n\
         1\tvalid\t5\t-\t\"LEG_NOTES\"\n"
    );

    reset_swarm.replace(1);
    let rep_events_after_offline = reset_swarm.events_named("agent_replaced");
    assert_eq!(rep_events_after_offline.len(), 2);
    assert_eq!(rep_events_after_offline[1]["leg"], 3);

    reset_swarm.public_gate("part3-leg3", "");
    reset_swarm.continued("agents_ended");
    assert_eq!(read(&reset_swarm.work(1, "leg3_num")), "1\n");
    assert_eq!(
        read(&reset_swarm.work(1, "leg3_listing")),
        "number\tverdict\tmeasure\trecord\tfeedback\n\
         1\tvalid\t1\trecord\t\"LEG_NOTES\"\n"
    );
}

#[test]
fn relay_config_validation_rejects_invalid_thresholds_and_objective_mismatches() {
    let invalid_cases = [
        (
            "relay",
            json!({ "leg_budget_dollars": 1.0 }),
            "unknown field `relay`",
        ),
        ("leg_dollars", json!(0.0), "leg_dollars"),
        ("leg_dollars", json!(-1.5), "leg_dollars"),
        ("leg_dollars", json!(20.0), "budget_dollars"),
        ("stall_dollars", json!(0.0), "stall_dollars"),
        (
            "referee",
            json!({ "kind": "plateau", "check_every_turns": 0 }),
            "check_every_turns",
        ),
        ("referee", json!({ "kind": "unknown" }), "referee"),
    ];

    for (key, cfg_val, expected) in invalid_cases {
        let swarm = Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"]).with(key, cfg_val);
        let err = swarm.refused();
        assert!(
            err.contains(expected),
            "key={key}: expected {expected:?} in error, got: {err}"
        );
        assert!(!swarm.root.join("agent-ran").exists());
        assert!(!swarm.run.join("journal.jsonl").exists());
    }

    let stall_too_small = Swarm::new(&["exit 1", "exit 1"])
        .with("budget_dollars", json!(20.0))
        .with("leg_dollars", json!(5.0))
        .with("stall_dollars", json!(9.0));
    let stall_err = stall_too_small.refused();
    assert!(stall_err.contains("stall_dollars"), "{stall_err}");

    let catalog_seed = Swarm::new(&["exit 1"])
        .judge_collection()
        .with("baton", json!("seed"));
    let cat_err = catalog_seed.refused();
    assert!(
        cat_err.contains("seed") && cat_err.contains("catalog"),
        "{cat_err}"
    );
}

#[test]
fn single_direction_relay_defers_while_unsettled_resets_via_referee_and_seeds_record() {
    use std::sync::{Arc, Mutex};

    let referee_reqs = Arc::new(Mutex::new(Vec::<Value>::new()));
    let agent_turns = Arc::new(Mutex::new(0_usize));

    let referee_reqs_bg = Arc::clone(&referee_reqs);
    let agent_turns_bg = Arc::clone(&agent_turns);

    let (port, _all_seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let has_tools = body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty());
        if !has_tools {
            referee_reqs_bg
                .lock()
                .expect("lock referee")
                .push(body.clone());
            let reply = json!({
                "decision": "RESET",
                "plateau_score": 88,
                "diagnosis": "Grinding sweep.py hyperparameters in local basin.",
            })
            .to_string();
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(&reply, 20_000, 0, 5_000),
            );
        }

        let input_str = body["input"].to_string();
        let is_leg2 = input_str.contains("seeded with the current record files (measure: 10)");
        let mut turn_guard = agent_turns_bg.lock().expect("lock turns");
        *turn_guard += 1;
        let call_num = *turn_guard;
        drop(turn_guard);

        if !is_leg2 {
            match call_num {
                1 => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l1_c1",
                        "printf 'hold sub1 10\\n' > answer && submit answer > sub1_num",
                        30_000,
                        0,
                        10_000,
                    ),
                ),
                2 => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l1_c2",
                        "until [ -e \"$PACKAGE/started-sub1\" ]; do sleep 0.02; done; printf 'lr = 1e-4\\n' > sweep.py && echo 'spent $42.50 tuning sweep.py' && touch turn2_done",
                        60_000,
                        0,
                        15_000,
                    ),
                ),
                3..=8 => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(&format!("l1_c{call_num}"), "true", 0, 0, 0),
                ),
                _ => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l1_c9",
                        "touch turn3_running && until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                        70_000,
                        0,
                        5_000,
                    ),
                ),
            }
        } else if input_str.contains("The run continues.") {
            if !input_str.contains("part2_sub_done") {
                (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l2_p2_c1",
                        "echo 7 > answer && submit answer > ../home/leg2_part2_num && until results | grep -q '^2\tvalid'; do sleep 0.02; done && echo part2_sub_done",
                        30_000,
                        0,
                        10_000,
                    ),
                )
            } else {
                (
                    200,
                    "text/event-stream",
                    openai_sse_message_with_usage("Completed leg 2 part 2.", 10_000, 0, 5_000),
                )
            }
        } else if !input_str.contains("leg2_sub1_judged") {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l2_c1",
                    "ls -A | sort > ../home/leg2_initial_files && cp answer ../home/seeded_answer && cp ../task.md ../home/leg2_task && echo 8 > answer && submit answer > ../home/leg2_sub1_num && until results | grep -q '^1\tvalid'; do sleep 0.02; done && results > ../home/leg2_results && echo leg2_sub1_judged",
                    30_000,
                    0,
                    10_000,
                ),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l2_c2",
                    "touch ../home/leg2_ready && until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    50_000,
                    0,
                    10_000,
                ),
            )
        }
    });

    let relay_judge = r#"n=$(cat answer); case "$n" in hold\ *) set -f; set -- $n; touch "$PACKAGE/started-$2"; [ -d "$PACKAGE/public" ] && touch "$PACKAGE/public/started-$2"; until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done; echo "{\"status\":\"valid\",\"score\":$3,\"feedback\":\"baseline $99.99 note\"}";; *) echo "{\"status\":\"valid\",\"score\":$n,\"feedback\":\"clean\"}";; esac"#;

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!("bwrap"))
        .with("minutes", json!(1.0))
        .with("budget_dollars", json!(50.0))
        .with(
            "prices",
            json!({ "input": 10.0, "cached_input": 5.0, "output": 20.0 }),
        )
        .with("context_window_tokens", json!(1_000_000))
        .with("leg_dollars", json!(25.0))
        .with(
            "referee",
            json!({ "kind": "plateau", "check_every_turns": 8 }),
        )
        .judge_json(json!({
            "sandbox": "none",
            "command": relay_judge,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        }));
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for("turn 3 running while sub1 held in judge", || {
        swarm.work(1, "turn3_running").exists()
            && swarm.package.join("started-sub1").exists()
            && swarm.status().contains("\nspend\t$2.20 / $50.00\n")
    });
    assert_eq!(
        referee_reqs.lock().expect("lock referee").len(),
        0,
        "referee must defer while submission 1 is unsettled in judge"
    );

    std::fs::write(swarm.package.join("open-sub1"), "").expect("release sub1");

    wait_for("leg 2 started, seeded, and submitted", || {
        swarm.run.join("agents/1/home/leg2_ready").exists()
    });

    assert_eq!(referee_reqs.lock().expect("lock referee").len(), 1);
    let ref_body = referee_reqs.lock().expect("lock referee")[0].clone();
    assert_eq!(ref_body["reasoning"]["effort"], "medium");
    let ref_input = ref_body["input"].to_string();
    assert!(ref_input.contains("sweep.py"), "{ref_input}");
    assert!(ref_input.contains("[NEW BEST]"), "{ref_input}");
    assert!(ref_input.contains("[redacted]"), "{ref_input}");
    assert!(!ref_input.contains("$42.50"), "{ref_input}");
    assert!(!ref_input.contains("$99.99"), "{ref_input}");

    assert!(!swarm.work(1, "sweep.py").exists());
    assert_eq!(
        read(&swarm.run.join("agents/1/home/leg2_initial_files")),
        "answer\n"
    );
    assert_eq!(
        read(&swarm.run.join("agents/1/home/seeded_answer")),
        "hold sub1 10\n"
    );
    let leg2_task = read(&swarm.run.join("agents/1/home/leg2_task"));
    assert!(
        leg2_task.contains(
            "- Your working directory was seeded with the current record files (measure: 10)."
        ),
        "{leg2_task}"
    );
    assert!(leg2_task.contains("read-only in"), "{leg2_task}");
    assert_eq!(read(&swarm.run.join("agents/1/home/leg2_sub1_num")), "1\n");
    assert!(!swarm.run.join("parts").exists());

    let leg_resets = swarm.events_named("leg_reset");
    assert_eq!(leg_resets.len(), 1);
    assert_eq!(leg_resets[0]["agent"], 1);
    assert_eq!(leg_resets[0]["from_leg"], 1);
    assert_eq!(leg_resets[0]["leg"], 2);
    assert_eq!(leg_resets[0]["reason"], "referee");
    assert_eq!(leg_resets[0]["plateau_score"], 88);
    assert!((leg_resets[0]["dollars"].as_f64().expect("dollars") - 2.20).abs() < 1e-9);

    let ref_events = swarm.events_named("referee_check");
    assert_eq!(ref_events.len(), 1);
    assert!(
        (ref_events[0]["referee_spend_dollars"]
            .as_f64()
            .expect("ref spend")
            - 0.30)
            .abs()
            < 1e-9
    );

    wait_for(
        "status reflects leg 1 frozen + leg 2 live + referee spend",
        || {
            let st = swarm.status();
            st.contains("\nspend\t$3.70 / $50.00\n") && st.contains("\nreferee_spend\t$0.30\n")
        },
    );

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let status_after_part1 = swarm.status();
    assert!(
        status_after_part1.contains("\nspend\t$3.70 / $50.00\n"),
        "{status_after_part1}"
    );
    assert!(
        status_after_part1.contains("\nreferee_spend\t$0.30\n"),
        "{status_after_part1}"
    );
    assert!(status_after_part1.contains("leg 2"), "{status_after_part1}");

    swarm.continued("agents_finished");
    assert_eq!(read(&swarm.run.join("agents/1/home/leg2_part2_num")), "2\n");
    let status_after_part2 = swarm.status();
    assert!(
        status_after_part2.contains("\nspend\t$4.40 / $50.00\n"),
        "{status_after_part2}"
    );
    assert!(
        status_after_part2.contains("\nreferee_spend\t$0.30\n"),
        "{status_after_part2}"
    );
}

#[test]
fn leg_budget_reset_with_late_inflight_pareto_win_and_sparse_frontier_seeding() {
    use std::sync::{Arc, Mutex};

    let leg1_turns = Arc::new(Mutex::new(0_usize));
    let leg2_turns = Arc::new(Mutex::new(0_usize));
    let leg3_turns = Arc::new(Mutex::new(0_usize));

    let l1_bg = Arc::clone(&leg1_turns);
    let l2_bg = Arc::clone(&leg2_turns);
    let l3_bg = Arc::clone(&leg3_turns);

    let (port, _seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let has_tools = body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty());
        if !has_tools {
            let reply = json!({
                "decision": "RESET",
                "plateau_score": 92,
                "diagnosis": "Perturbing along the same loss-speed curve.",
            })
            .to_string();
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(&reply, 100, 0, 50),
            );
        }

        let input_str = body["input"].to_string();
        if input_str.contains("frontier entry 4") {
            let mut g = l3_bg.lock().expect("l3");
            *g += 1;
            let t = *g;
            drop(g);
            if t == 1 {
                return (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l3_c1",
                        "ls -A | sort > ../home/l3_files && cp answer ../home/l3_seeded_answer && cp ../task.md ../home/l3_task && touch ../home/l3_done",
                        100,
                        0,
                        50,
                    ),
                );
            }
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Leg 3 verified sparse seed.", 100, 0, 50),
            );
        }

        if input_str.contains("LEG2_MARKER_READY") || input_str.contains("frontier entry 1") {
            let mut g = l2_bg.lock().expect("l2");
            *g += 1;
            let t = *g;
            drop(g);
            if t == 1 {
                return (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l2_c1",
                        "touch ../home/l2_started && ls -A ../inbox > ../home/l2_inbox_after_p1 && cp \"$SMENOS_RUN/frontier/frontier.json\" ../home/l2_frontier_after_p1.json && touch ../home/l2_checked_p1 && until [ -e \"$PACKAGE/allow-l2-reset\" ]; do sleep 0.02; done && printf '{\"status\":\"valid\",\"score\":{\"loss\":20.0,\"speed\":100.0},\"feedback\":\"p2_extreme\"}\\n' > answer && submit answer && until results | grep -q '^1\tvalid'; do sleep 0.02; done && printf '{\"status\":\"valid\",\"score\":{\"loss\":19.0,\"speed\":96.0},\"feedback\":\"p3_crowded\"}\\n' > answer && submit answer && until results | grep -q '^2\tvalid'; do sleep 0.02; done && printf '{\"status\":\"valid\",\"score\":{\"loss\":5.0,\"speed\":75.0},\"feedback\":\"p4_sparse\"}\\n' > answer && submit answer && until results | grep -q '^3\tvalid'; do sleep 0.02; done && echo LEG2_MARKER_READY",
                        500,
                        0,
                        100,
                    ),
                );
            }
            if t <= 8 {
                return (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(&format!("l2_c{t}"), "true", 0, 0, 0),
                );
            }
            return (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    &format!("l2_hold_{t}"),
                    "mkfifo /tmp/hold_l2 && read -r _ < /tmp/hold_l2",
                    500,
                    0,
                    100,
                ),
            );
        }

        let mut g = l1_bg.lock().expect("l1");
        *g += 1;
        let t = *g;
        drop(g);
        if t == 1 {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l1_c1",
                    "printf 'hold p1 {\"status\":\"valid\",\"score\":{\"loss\":1.0,\"speed\":10.0},\"feedback\":\"L1_WIN\"}\\n' > answer && submit answer > ../home/l1_num && until [ -e \"$PACKAGE/started-p1\" ]; do sleep 0.02; done",
                    1_000,
                    0,
                    0,
                ),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l1_c2",
                    "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    1_500,
                    0,
                    0,
                ),
            )
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!("bwrap"))
        .with("minutes", json!(5.0))
        .judge_concurrency(2)
        .with("budget_dollars", json!(50.0))
        .with(
            "prices",
            json!({ "input": 100.0, "cached_input": 0.0, "output": 100.0 }),
        )
        .with("context_window_tokens", json!(100_000))
        .with("leg_dollars", json!(0.20))
        .with(
            "referee",
            json!({ "kind": "plateau", "check_every_turns": 8 }),
        )
        .judge_metrics(json!({ "loss": "lower", "speed": "higher" }));
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for(
        "leg 1 hit leg_budget and waited for p1 to settle before resetting",
        || {
            swarm.package.join("started-p1").exists()
                && swarm.status().contains("\nspend\t$0.25 / $50.00\n")
        },
    );
    assert!(
        swarm.events_named("leg_reset").is_empty(),
        "leg 1 must wait for unsettled submission p1 to settle before resetting"
    );
    assert!(!swarm.run.join("results/1/1.json").exists());

    std::fs::write(swarm.package.join("open-p1"), "").expect("release p1");
    wait_for(
        "leg 2 started after p1 settled and checked frontier",
        || {
            swarm.events_named("leg_reset").len() == 1
                && swarm.run.join("agents/1/home/l2_checked_p1").exists()
        },
    );
    assert_eq!(swarm.events_named("leg_reset")[0]["reason"], "leg_budget");
    assert_eq!(
        read(&swarm.run.join("agents/1/home/l2_inbox_after_p1")),
        "",
        "leg 1 submission settlement must not deliver stale inbox message to leg 2"
    );
    let l2_frontier_after_p1: Value = serde_json::from_str(&read(
        &swarm.run.join("agents/1/home/l2_frontier_after_p1.json"),
    ))
    .expect("l2_frontier_after_p1.json");
    assert_eq!(
        l2_frontier_after_p1,
        json!([{ "id": 1, "metrics": { "loss": 1.0, "speed": 10.0 } }])
    );
    swarm.public_gate("allow-l2-reset", "");

    wait_for("leg 3 seeded with sparse frontier entry", || {
        swarm.run.join("agents/1/home/l3_done").exists()
    });

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let leg_resets = swarm.events_named("leg_reset");
    assert_eq!(leg_resets.len(), 2);
    assert_eq!(leg_resets[0]["reason"], "leg_budget");
    assert_eq!(leg_resets[1]["reason"], "referee");
    assert_eq!(leg_resets[1]["leg"], 3);

    assert!(!swarm.run.join("agents/1/home/l2_checked_p1").exists());
    assert_eq!(read(&swarm.run.join("agents/1/home/l3_files")), "answer\n");
    let seeded_answer = read(&swarm.run.join("agents/1/home/l3_seeded_answer"));
    assert!(
        seeded_answer.contains("\"loss\":5.0") && seeded_answer.contains("\"speed\":75.0"),
        "expected sparse frontier entry 4 (loss=5, speed=75), got: {seeded_answer}"
    );
    let l3_task = read(&swarm.run.join("agents/1/home/l3_task"));
    assert!(
        l3_task.contains("- Your working directory was seeded with the files of frontier entry 4 (loss=5 speed=75)."),
        "{l3_task}"
    );

    let frontier_json: Value =
        serde_json::from_str(&read(&swarm.run.join("frontier/frontier.json")))
            .expect("frontier.json");
    assert_eq!(frontier_json.as_array().expect("array").len(), 4);
}

#[test]
fn catalog_referee_reset_wipes_work_clean_while_preserving_readonly_catalog() {
    use std::sync::{Arc, Mutex};

    let leg1_turns = Arc::new(Mutex::new(0_usize));
    let leg2_started = Arc::new(Mutex::new(false));
    let referee_prompts = Arc::new(Mutex::new(Vec::<String>::new()));

    let l1_bg = Arc::clone(&leg1_turns);
    let l2_bg = Arc::clone(&leg2_started);
    let ref_bg = Arc::clone(&referee_prompts);

    let (port, _seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let has_tools = body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty());
        if !has_tools {
            ref_bg
                .lock()
                .expect("ref")
                .push(body["instructions"].as_str().unwrap_or_default().to_owned());
            *l2_bg.lock().expect("l2") = true;
            let reply = json!({
                "decision": "RESET",
                "plateau_score": 91,
                "diagnosis": "Re-auditing vault/reentrancy without opening a new attack surface.",
            })
            .to_string();
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(&reply, 500, 0, 100),
            );
        }

        if *l2_bg.lock().expect("l2") && !body["input"].to_string().contains("cat_l1_c1") {
            let input_str = body["input"].to_string();
            if !input_str.contains("CATALOG_LEG2_CHECKED") {
                return (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "cat_l2_c1",
                        "ls -A > ../home/leg2_work_ls && cp \"$SMENOS_RUN/catalog/catalog.json\" ../home/leg2_catalog.json && cp \"$SMENOS_RUN/catalog/1/poc.txt\" ../home/leg2_poc.txt && echo CATALOG_LEG2_CHECKED && touch ../home/leg2_done",
                        500,
                        0,
                        100,
                    ),
                );
            }
            return (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cat_l2_c2",
                    "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    500,
                    0,
                    100,
                ),
            );
        }

        let mut g = l1_bg.lock().expect("l1");
        *g += 1;
        let t = *g;
        drop(g);
        match t {
            1 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cat_l1_c1",
                    "printf '{\"status\":\"valid\",\"key\":\"vault/reentrancy\",\"feedback\":\"confirmed\"}\\n' > poc.txt && submit poc.txt && until results | grep -q '^1\tvalid'; do sleep 0.02; done && echo scratch > notes.txt && echo fuzz > fuzz.py",
                    500,
                    0,
                    100,
                ),
            ),
            2 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cat_l1_c2",
                    "echo 'circling on vault/reentrancy' >> notes.txt",
                    600,
                    0,
                    100,
                ),
            ),
            3..=8 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(&format!("cat_l1_c{t}"), "true", 0, 0, 0),
            ),
            _ => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    &format!("cat_l1_hold_{t}"),
                    "mkfifo /tmp/hold_cat_l1 && read -r _ < /tmp/hold_cat_l1",
                    700,
                    0,
                    50,
                ),
            ),
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!("bwrap"))
        .with("minutes", json!(5.0))
        .with("context_window_tokens", json!(100_000))
        .with("leg_dollars", json!(10.0))
        .with(
            "referee",
            json!({ "kind": "plateau", "check_every_turns": 8 }),
        )
        .judge_json(json!({
            "sandbox": "none",
            "command": "cat poc.txt",
            "objective": { "kind": "catalog" },
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        }));
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for("leg 2 checked empty work and intact catalog", || {
        !swarm.events_named("leg_reset").is_empty()
            && swarm.run.join("agents/1/home/leg2_done").exists()
    });

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    assert_eq!(read(&swarm.run.join("agents/1/home/leg2_work_ls")), "");
    let cat_json: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/home/leg2_catalog.json")))
            .expect("leg2 catalog.json");
    assert_eq!(
        cat_json,
        json!([{
            "id": 1,
            "key": "vault/reentrancy"
        }])
    );
    assert!(read(&swarm.run.join("agents/1/home/leg2_poc.txt")).contains("vault/reentrancy"));
    let prompts = referee_prompts.lock().expect("ref");
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].contains("catalog") || prompts[0].contains("key"),
        "{}",
        prompts[0]
    );
    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0]["reason"], "referee");
    assert_eq!(resets[0]["plateau_score"], 91);
}

#[test]
fn relay_context_window_cap_below_threshold_continue_and_referee_usage_limit_quiesce() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let turn_counter = Arc::new(Mutex::new(0_usize));
    let tc_bg = Arc::clone(&turn_counter);

    let (port, _seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let has_tools = body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty());
        if !has_tools {
            let below_reply = json!({
                "decision": "RESET",
                "plateau_score": 79,
                "diagnosis": "Below threshold 80 so must continue.",
            })
            .to_string();
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(&below_reply, 100, 0, 20),
            );
        }

        let mut tc = tc_bg.lock().expect("tc");
        *tc += 1;
        let t = *tc;
        drop(tc);

        match t {
            1 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cw_c1",
                    "cp ../task.md ../home/leg1_task && echo 4 > answer && submit answer && until results | grep -q '^1\tvalid'; do sleep 0.02; done && echo dirty > unshared.txt",
                    200,
                    0,
                    50,
                ),
            ),
            2..=8 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(&format!("cw_pad_{t}"), "true", 0, 0, 0),
            ),
            9 => (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Pausing on leg 1.", 250, 0, 50),
            ),
            10 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cw_c3",
                    "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    9_000,
                    0,
                    1_500,
                ),
            ),
            11 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cw_c4",
                    "ls -A | sort > ../home/leg2_files && cp ../task.md ../home/leg2_task && touch ../home/leg2_done",
                    200,
                    0,
                    50,
                ),
            ),
            _ => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cw_c5",
                    "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    200,
                    0,
                    50,
                ),
            ),
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .starting_record("10\n")
        .with("sandbox", json!("bwrap"))
        .with("baton", json!("blind"))
        .with("minutes", json!(5.0))
        .with("context_window_tokens", json!(10_000))
        .with("budget_dollars", json!(100.0))
        .with("leg_dollars", json!(50.0))
        .with(
            "referee",
            json!({ "kind": "plateau", "check_every_turns": 8 }),
        );
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for("leg 2 after context_window reset", || {
        swarm.run.join("agents/1/home/leg2_done").exists()
    });
    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let ref_ev = swarm.events_named("referee_check");
    assert_eq!(ref_ev.len(), 1);
    assert_eq!(ref_ev[0]["decision"], "RESET");
    assert_eq!(ref_ev[0]["plateau_score"], 79);

    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0]["reason"], "context_window");
    assert_eq!(resets[0]["from_leg"], 1);
    assert_eq!(resets[0]["leg"], 2);

    assert_eq!(read(&swarm.run.join("agents/1/home/leg2_files")), "");
    let leg2_task = read(&swarm.run.join("agents/1/home/leg2_task"));
    assert!(
        !leg2_task.contains("Your working directory was seeded"),
        "{leg2_task}"
    );

    let anthropic_listener = TcpListener::bind("127.0.0.1:0").expect("bind anthropic mock");
    let anthropic_port = anthropic_listener.local_addr().expect("addr").port();
    let anth_turns = Arc::new(Mutex::new(0_usize));
    let anth_turns_bg = Arc::clone(&anth_turns);
    let or_ref_done = Arc::new(Mutex::new(false));
    let anth_ref_done_bg = Arc::clone(&or_ref_done);
    std::thread::spawn(move || {
        for stream in anthropic_listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0_usize;
            let mut api_key: Option<String> = None;
            let mut has_auth = false;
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
                    if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    } else if k.eq_ignore_ascii_case("x-api-key") {
                        api_key = Some(v.trim().to_owned());
                    } else if k.eq_ignore_ascii_case("authorization") {
                        has_auth = true;
                    }
                }
            }
            assert_eq!(api_key.as_deref(), Some("sk-ant-api03-test"));
            assert!(!has_auth, "anthropic requests must not send authorization");
            let mut buf = vec![0_u8; content_length];
            let _ = reader.read_exact(&mut buf);
            let body: Value = serde_json::from_slice(&buf).unwrap_or(Value::Null);
            let has_tools = body.get("tools").is_some();
            let mut writer = stream;
            if has_tools {
                let mut g = anth_turns_bg.lock().expect("anth_turns");
                *g += 1;
                let turn = *g;
                let cmd = match turn {
                    1 => "{\"command\":\"touch a1_ran\"}",
                    2..=8 => "{\"command\":\"true\"}",
                    _ => {
                        "{\"command\":\"until [ -e \\\"$PACKAGE/never-open\\\" ]; do sleep 0.05; done\"}"
                    }
                };
                drop(g);
                let tool_id = format!("tu_{turn}");
                let sse = format!(
                    "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_stop\ndata: {}\n\nevent: message_delta\ndata: {}\n\nevent: message_stop\ndata: {}\n\n",
                    json!({"type":"message_start","message":{"usage":{"input_tokens":600,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":tool_id,"name":"bash","input":{}}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":cmd}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":20}}),
                    json!({"type":"message_stop"})
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = writer.write_all(resp.as_bytes());
            } else if body.to_string().contains("a1_ran") {
                let err_body = json!({"error":{"message":"Usage limit reached"}}).to_string();
                let resp = format!(
                    "HTTP/1.1 402 Payment Required\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                    err_body.len()
                );
                let _ = writer.write_all(resp.as_bytes());
            } else {
                *anth_ref_done_bg.lock().expect("or_ref") = true;
                let ok_body = json!({
                    "content": [{
                        "type": "text",
                        "text": "{\"decision\":\"CONTINUE\",\"plateau_score\":15,\"diagnosis\":\"Exploring actively.\"}"
                    }],
                    "usage": {
                        "input_tokens": 300,
                        "output_tokens": 25
                    }
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_body}",
                    ok_body.len()
                );
                let _ = writer.write_all(resp.as_bytes());
            }
            let _ = writer.flush();
        }
    });

    let openrouter_turns = Arc::new(Mutex::new(0_usize));
    let or_bg = Arc::clone(&openrouter_turns);
    let or_ref_bg = Arc::clone(&or_ref_done);
    let (or_port, _or_seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let has_tools = body.get("tools").is_some();
        if !has_tools {
            *or_ref_bg.lock().expect("or_ref") = true;
            let non_sse = json!({
                "choices": [{
                    "message": {
                        "content": "{\"decision\":\"CONTINUE\",\"plateau_score\":15,\"diagnosis\":\"Exploring actively.\"}"
                    }
                }],
                "usage": {
                    "prompt_tokens": 300,
                    "prompt_tokens_details": { "cached_tokens": 0 },
                    "completion_tokens": 25
                }
            })
            .to_string();
            return (200, "application/json", non_sse);
        }
        let mut g = or_bg.lock().expect("or");
        *g += 1;
        let t = *g;
        drop(g);
        if t <= 8 {
            let cmd = if t == 1 { "echo or_step1" } else { "true" };
            let chunk1 = json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": format!("or_tc_{t}"),
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": json!({ "command": cmd }).to_string(),
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            });
            let chunk2 = json!({
                "choices": [{ "delta": {}, "finish_reason": "tool_calls" }],
                "usage": { "prompt_tokens": 700, "completion_tokens": 30 }
            });
            (
                200,
                "text/event-stream",
                format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n"),
            )
        } else if t == 9 {
            let chunk1 = json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "or_tc_9",
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": "{\"command\":\"until [ -e \\\"$PACKAGE/a1-quiesced\\\" ]; do sleep 0.02; done && echo or_ok\"}"
                            }
                        }]
                    },
                    "finish_reason": null
                }]
            });
            let chunk2 = json!({
                "choices": [{ "delta": {}, "finish_reason": "tool_calls" }],
                "usage": { "prompt_tokens": 750, "completion_tokens": 30 }
            });
            (
                200,
                "text/event-stream",
                format!("data: {chunk1}\n\ndata: {chunk2}\n\ndata: [DONE]\n\n"),
            )
        } else {
            let chunk1 = json!({
                "choices": [{
                    "delta": { "content": "OpenRouter agent done." },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 800, "completion_tokens": 20 }
            });
            (
                200,
                "text/event-stream",
                format!("data: {chunk1}\n\ndata: [DONE]\n\n"),
            )
        }
    });

    let multi =
        configure_real_agent(Swarm::new(&["exit 1", "exit 1"]), or_port).manifest_json(json!({
            "roles": {
                "claude-worker": "seed",
                "or-worker": "seed",
            },
            "objective": {
                "kind": "single-direction",
                "direction": "lower",
            },
            "judge": {
                "sandbox": "none",
                "command": JUDGE,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            },
        }));
    multi.add_account(
        "anthropic",
        &json!({ "api_key": "sk-ant-api03-test" }).to_string(),
    );
    multi.add_account(
        "openrouter",
        &json!({ "api_key": "sk-or-v1-test" }).to_string(),
    );

    let multi = multi
        .with("sandbox", json!("bwrap"))
        .with("minutes", json!(1.0))
        .with("provider", json!("openrouter"))
        .with("model", json!("or-model"))
        .with("api_base", json!(format!("http://127.0.0.1:{or_port}/v1")))
        .with("account", json!("openrouter"))
        .with("context_window_tokens", json!(10_000))
        .with(
            "agents",
            json!([
                {
                    "name": "claude-worker",
                    "count": 1,
                    "provider": "anthropic",
                    "model": "claude-test",
                    "api_base": format!("http://127.0.0.1:{anthropic_port}/v1"),
                    "account": "anthropic",
                    "max_output_tokens": 1024,
                },
                {
                    "name": "or-worker",
                    "count": 1,
                }
            ]),
        )
        .with("budget_dollars", json!(200.0))
        .with("leg_dollars", json!(50.0))
        .with(
            "referee",
            json!({ "kind": "plateau", "check_every_turns": 8 }),
        );

    let multi_child = multi.spawn();
    wait_for(
        "agent 1 quiesced by referee usage limit and agent 2 referee ran",
        || {
            !multi.events_named("agent_quiesced").is_empty()
                && !multi.events_named("referee_check").is_empty()
                && *or_ref_done.lock().expect("or_ref")
        },
    );
    multi.public_gate("a1-quiesced", "");
    let out = finished(multi_child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(multi.end()["reason"], "agents_finished");
    let quiesced = multi.events_named("agent_quiesced");
    assert_eq!(quiesced.len(), 1);
    assert_eq!(quiesced[0]["agent"], 1);
    assert_eq!(quiesced[0]["reason"], "usage_limit");
    let or_checks = multi.events_named("referee_check");
    assert_eq!(or_checks.len(), 1);
    assert_eq!(or_checks[0]["agent"], 2);
    assert_eq!(or_checks[0]["decision"], "CONTINUE");
}
