use super::*;

#[test]
fn leg_scoped_auto_replace_and_cross_reset_inflight_isolation() {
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
    cp "$SMENOS_BATON/record.json" leg2_seen_record.json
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
    .with("sandbox", json!(HOST_SANDBOX))
    .judge_concurrency(2)
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "sandbox": "none",
            "command": reset_judge,
            "time_limit_seconds": 30,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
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
    reset_swarm.replace(1);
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
    assert_eq!(seen_rec, json!({ "id": 1, "measure": 20.0 }));
    assert_eq!(read(&reset_swarm.work(1, "leg2_inbox_before")), "");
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
                openai_sse_message_with_usage(&reply, 20_000, 5_000),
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
                        "printf 'hold sub1 10\\n' > answer && submit answer > /dev/null",
                        30_000,
                        10_000,
                    ),
                ),
                2 => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l1_c2",
                        "until [ -e \"$PACKAGE/started-sub1\" ]; do sleep 0.02; done; printf 'lr = 1e-4\\n' > sweep.py && echo 'spent $42.50 tuning sweep.py'",
                        60_000,
                        15_000,
                    ),
                ),
                3..=8 => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(&format!("l1_c{call_num}"), "true", 0, 0),
                ),
                _ => (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l1_c9",
                        "touch turn3_running && mkfifo \"${TMPDIR:-/tmp}/hold_l1\" && exec 3<>\"${TMPDIR:-/tmp}/hold_l1\" && read _ <&3",
                        70_000,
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
                        10_000,
                    ),
                )
            } else {
                (
                    200,
                    "text/event-stream",
                    openai_sse_message_with_usage("Completed leg 2 part 2.", 10_000, 5_000),
                )
            }
        } else if !input_str.contains("leg2_sub1_judged") {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l2_c1",
                    "ls -A | sort > ../home/leg2_initial_files && cp answer ../home/seeded_answer && cp ../task.md ../home/leg2_task && echo 8 > answer && submit answer > ../home/leg2_sub1_num && until results | grep -q '^1\tvalid'; do sleep 0.02; done && echo leg2_sub1_judged",
                    30_000,
                    10_000,
                ),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l2_c2",
                    "touch ../home/leg2_ready && mkfifo \"${TMPDIR:-/tmp}/hold_l2\" && exec 3<>\"${TMPDIR:-/tmp}/hold_l2\" && read _ <&3",
                    50_000,
                    10_000,
                ),
            )
        }
    });

    let relay_judge = r#"n=$(cat answer); case "$n" in hold\ *) set -f; set -- $n; touch "$PACKAGE/started-$2"; [ -d "$PACKAGE/public" ] && touch "$PACKAGE/public/started-$2"; until [ -e "$PACKAGE/open-$2" ]; do sleep 0.02; done; echo "{\"status\":\"valid\",\"score\":$3,\"feedback\":\"baseline $99.99 note\"}";; *) echo "{\"status\":\"valid\",\"score\":$n,\"feedback\":\"clean\"}";; esac"#;

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(1.0))
        .with("budget_dollars", json!(50.0))
        .with(
            "prices",
            json!({ "input": 10.0, "cached_input": 5.0, "output": 20.0 }),
        )
        .with("context_window_tokens", json!(1_000_000))
        .with("leg_dollars", json!(25.0))
        .with(
            "referee_model",
            json!({
                "provider": "openai-responses",
                "model": "gpt-5-referee",
                "reasoning_effort": "medium",
                "api_base": format!("http://127.0.0.1:{port}/v1"),
                "prices": { "input": 10.0, "cached_input": 5.0, "output": 20.0 }
            }),
        )
        .with(
            "referee",
            json!({
                "command": "python3 \"$PACKAGE/referee/relay_slot.py\"",
                "scope": "slot",
                "check_every_turns": 8,
                "sandbox": HOST_SANDBOX,
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728
            }),
        )
        .manifest_json(json!({
            "objective": { "kind": "single-direction", "direction": "lower" },
            "judge": {
                "sandbox": "none",
                "command": relay_judge,
                "time_limit_seconds": 30,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            },
        }));
    std::fs::create_dir_all(swarm.package.join("referee")).expect("mkdir referee");
    std::fs::write(
        swarm.package.join("referee/relay_slot.py"),
        r#"import http.client, json, os, socket, sys
class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, p):
        super().__init__('localhost', timeout=20)
        self.p = p
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(self.p)
        self.sock = s
inp = json.loads(sys.stdin.read() or '{}')
conn = UnixHTTP(os.environ['SMENOS_PROXY_SOCKET'])
body = {'model': os.environ['SMENOS_REFEREE_MODEL'], 'store': False, 'reasoning': {'effort': 'medium'}, 'input': [{'role': 'user', 'content': json.dumps(inp)}]}
conn.request('POST', '/responses', body=json.dumps(body).encode(), headers={'Content-Type': 'application/json'})
resp = conn.getresponse()
resp.read()
conn.close()
print(json.dumps({'actions': [{'kind': 'reset_leg', 'agent': int(inp['agent']), 'reason': 'stuck in loop'}]}))
"#,
    )
    .expect("write relay_slot.py");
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
    assert_eq!(ref_body["model"], "gpt-5-referee");
    assert_eq!(ref_body["reasoning"]["effort"], "medium");
    let ref_input = ref_body["input"].to_string();
    assert!(ref_input.contains("sweep.py"), "{ref_input}");
    assert!(ref_input.contains("recent_trace"), "{ref_input}");
    assert!(ref_input.contains("active_baton_ids"), "{ref_input}");
    assert!(!ref_input.contains("digest"), "{ref_input}");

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

    let leg_resets = swarm.events_named("leg_reset");
    assert_eq!(leg_resets.len(), 1);
    assert_eq!(leg_resets[0]["agent"], 1);
    assert_eq!(leg_resets[0]["from_leg"], 1);
    assert_eq!(leg_resets[0]["leg"], 2);
    assert_eq!(leg_resets[0]["reason"], "referee");
    assert_eq!(leg_resets[0]["diagnosis"], "stuck in loop");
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
fn catalog_referee_reset_wipes_work_clean_while_preserving_readonly_catalog() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize},
    };

    let leg1_turns = Arc::new(AtomicUsize::new(0));
    let leg2_started = Arc::new(AtomicBool::new(false));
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
            ref_bg.lock().expect("ref").push(body["input"].to_string());
            l2_bg.store(true, Ordering::SeqCst);
            let reply = json!({
                "decision": "RESET",
                "plateau_score": 91,
                "diagnosis": "Re-auditing vault/reentrancy without opening a new attack surface.",
            })
            .to_string();
            return (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(&reply, 500, 100),
            );
        }

        if l2_bg.load(Ordering::SeqCst) && !body["input"].to_string().contains("cat_l1_c1") {
            let input_str = body["input"].to_string();
            if !input_str.contains("CATALOG_LEG2_CHECKED") {
                return (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "cat_l2_c1",
                        "ls -A > ../home/leg2_work_ls && cp \"$SMENOS_BATON/catalog.json\" ../home/leg2_catalog.json && cp \"$SMENOS_BATON/1/poc.txt\" ../home/leg2_poc.txt && echo CATALOG_LEG2_CHECKED && touch ../home/leg2_done",
                        500,
                        100,
                    ),
                );
            }
            return (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cat_l2_c2",
                    "mkfifo /tmp/hold_cat_l2 && exec 3<>/tmp/hold_cat_l2 && read _ <&3",
                    500,
                    100,
                ),
            );
        }

        let t = l1_bg.fetch_add(1, Ordering::SeqCst) + 1;
        match t {
            1 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cat_l1_c1",
                    "printf '{\"status\":\"valid\",\"key\":\"vault/reentrancy\",\"feedback\":\"confirmed\"}\\n' > poc.txt && submit poc.txt && until results | grep -q '^1\tvalid'; do sleep 0.02; done && echo scratch > notes.txt && echo fuzz > fuzz.py",
                    500,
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
                    100,
                ),
            ),
            _ => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    &format!("cat_l1_hold_{t}"),
                    "mkfifo /tmp/hold_cat_l1 && exec 3<>/tmp/hold_cat_l1 && read _ <&3",
                    700,
                    50,
                ),
            ),
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(5.0))
        .with("leg_dollars", json!(10.0))
        .with(
            "referee_model",
            json!({
                "provider": "openai-responses",
                "model": "gpt-5-referee",
                "api_base": format!("http://127.0.0.1:{port}/v1"),
                "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
            }),
        )
        .with(
            "referee",
            json!({
                "command": "python3 \"$PACKAGE/referee/cat_slot.py\"",
                "scope": "slot",
                "check_every_turns": 2,
                "sandbox": HOST_SANDBOX,
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728
            }),
        )
        .manifest_json(json!({
            "objective": { "kind": "catalog" },
            "judge": {
                "sandbox": "none",
                "command": "cat poc.txt",
                "time_limit_seconds": 30,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            },
        }));
    std::fs::create_dir_all(swarm.package.join("referee")).expect("mkdir referee");
    std::fs::write(
        swarm.package.join("referee/cat_slot.py"),
        r#"import http.client, json, os, socket, sys
class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, p):
        super().__init__('localhost', timeout=20)
        self.p = p
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(self.p)
        self.sock = s
inp = json.loads(sys.stdin.read() or '{}')
conn = UnixHTTP(os.environ['SMENOS_PROXY_SOCKET'])
body = {'model': os.environ['SMENOS_REFEREE_MODEL'], 'store': False, 'input': [{'role': 'user', 'content': json.dumps(inp)}]}
conn.request('POST', '/responses', body=json.dumps(body).encode(), headers={'Content-Type': 'application/json'})
resp = conn.getresponse()
resp.read()
conn.close()
print(json.dumps({'actions': [{'kind': 'reset_leg', 'agent': int(inp['agent']), 'reason': 'catalog reset'}]}))
"#,
    )
    .expect("write cat_slot.py");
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
    assert_eq!(resets[0]["diagnosis"], "catalog reset");
}

#[test]
fn relay_context_window_cap_below_threshold_continue_and_referee_usage_limit_quiesce() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize},
    };

    let turn_counter = Arc::new(AtomicUsize::new(0));
    let tc_bg = Arc::clone(&turn_counter);
    let below_checked = Arc::new(AtomicBool::new(false));
    let below_checked_bg = Arc::clone(&below_checked);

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
                openai_sse_message_with_usage(&below_reply, 100, 20),
            );
        }

        let t = tc_bg.fetch_add(1, Ordering::SeqCst) + 1;

        match t {
            1 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cw_c1",
                    "echo 4 > answer && submit answer && until results | grep -q '^1\tvalid'; do sleep 0.02; done",
                    200,
                    50,
                ),
            ),
            2..=8 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(&format!("cw_pad_{t}"), "true", 0, 0),
            ),
            9 => {
                while !below_checked_bg.load(Ordering::SeqCst) {
                    pause_poll();
                }
                (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage("cw_cap", "echo cw_exceeded", 9_000, 1_500),
                )
            }
            _ => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "cw_hold",
                    "mkfifo /tmp/hold_cw && exec 3<>/tmp/hold_cw && read _ <&3",
                    250,
                    50,
                ),
            ),
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .starting_record("10\n")
        .with("sandbox", json!(HOST_SANDBOX))
        .with("baton", json!("observe"))
        .with("minutes", json!(5.0))
        .with("context_window_tokens", json!(10_000))
        .with("budget_dollars", json!(100.0))
        .with("leg_dollars", json!(50.0))
        .with(
            "referee",
            json!({
                "command": "python3 -c 'import json, sys; _ = sys.stdin.read(); print(json.dumps({\"actions\": []}))'",
                "scope": "slot",
                "check_every_turns": 8,
                "sandbox": HOST_SANDBOX,
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728
            }),
        );
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for("noop slot referee check recorded", || {
        !swarm.events_named("referee_check").is_empty()
    });
    assert!(
        swarm.events_named("leg_reset").is_empty(),
        "plateau_score 79 below threshold 80 must not emit leg_reset"
    );
    below_checked.store(true, Ordering::SeqCst);
    wait_for(
        "context_window leg_reset emitted after below-threshold continue",
        || !swarm.events_named("leg_reset").is_empty(),
    );
    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let ref_ev = swarm.events_named("referee_check");
    assert_eq!(ref_ev.len(), 1);
    assert_eq!(ref_ev[0]["status"], "ok");
    assert_eq!(ref_ev[0]["trigger"], "slot");
    assert_eq!(ref_ev[0]["actions_count"], 0);
    assert!(ref_ev[0].get("cancelled").is_none(), "{ref_ev:?}");
    assert!(ref_ev[0].get("stale_discarded").is_none(), "{ref_ev:?}");
    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 1, "{resets:?}");
    assert_eq!(resets[0]["reason"], "context_window");

    let anth_turns = Arc::new(AtomicUsize::new(0));
    let anth_turns_bg = Arc::clone(&anth_turns);
    let (anthropic_port, _) = spawn_http_server(move |req, _idx| {
        assert_eq!(
            req.headers.get("x-api-key").map(String::as_str),
            Some("sk-ant-api03-test")
        );
        assert!(
            !req.headers.contains_key("authorization"),
            "anthropic requests must not send authorization"
        );
        let body: Value = serde_json::from_str(&req.body).expect("valid anthropic json body");
        if body.get("tools").is_some() {
            let turn = anth_turns_bg.fetch_add(1, Ordering::SeqCst) + 1;
            let cmd = match turn {
                1 => "{\"command\":\"touch a1_ran\"}",
                2..=8 => "{\"command\":\"true\"}",
                _ => "{\"command\":\"mkfifo /tmp/hold_a1 && exec 3<>/tmp/hold_a1 && read _ <&3\"}",
            };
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
            (200, "text/event-stream", sse)
        } else {
            assert!(
                body.to_string().contains("a1_ran"),
                "unexpected non-agent1 referee request routed to anthropic: {body}"
            );
            (
                402,
                "application/json",
                json!({"error":{"message":"Usage limit reached"}}).to_string(),
            )
        }
    });

    let openrouter_turns = Arc::new(AtomicUsize::new(0));
    let or_bg = Arc::clone(&openrouter_turns);
    let a1_quiesced = Arc::new(AtomicBool::new(false));
    let a1_quiesced_bg = Arc::clone(&a1_quiesced);
    let (or_port, _or_seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let has_tools = body.get("tools").is_some();
        assert!(
            has_tools,
            "pinned Anthropic referee_model must not send referee requests to OpenRouter: {body}"
        );
        let t = or_bg.fetch_add(1, Ordering::SeqCst) + 1;
        if t <= 8 {
            if t == 8 {
                while !a1_quiesced_bg.load(Ordering::SeqCst) {
                    pause_poll();
                }
            }
            let (cmd, prompt_tokens) = match t {
                1 => ("echo or_step1", 700),
                8 => ("echo or_ok", 750),
                _ => ("true", 700),
            };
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
                "usage": { "prompt_tokens": prompt_tokens, "completion_tokens": 30 }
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
        .with("sandbox", json!(HOST_SANDBOX))
        .with("minutes", json!(1.0))
        .with("provider", json!("openrouter"))
        .with("model", json!("or-model"))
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
            "referee_model",
            json!({
                "provider": "anthropic",
                "model": "claude-test",
                "api_base": format!("http://127.0.0.1:{anthropic_port}/v1"),
                "account": "anthropic",
                "max_output_tokens": 1024,
                "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
            }),
        )
        .with(
            "referee",
            json!({
                "command": "python3 \"$PACKAGE/referee/quota_slot.py\"",
                "scope": "slot",
                "check_every_turns": 8,
                "sandbox": HOST_SANDBOX,
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728
            }),
        );
    std::fs::create_dir_all(multi.package.join("referee")).expect("mkdir referee");
    std::fs::write(
        multi.package.join("referee/quota_slot.py"),
        r#"import http.client, json, os, socket, sys
class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, p):
        super().__init__('localhost', timeout=20)
        self.p = p
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(self.p)
        self.sock = s
inp = json.loads(sys.stdin.read() or '{}')
conn = UnixHTTP(os.environ['SMENOS_PROXY_SOCKET'])
body = {'model': os.environ['SMENOS_REFEREE_MODEL'], 'max_tokens': 128, 'messages': [{'role': 'user', 'content': json.dumps(inp)}]}
conn.request('POST', '/messages', body=json.dumps(body).encode(), headers={'Content-Type': 'application/json'})
resp = conn.getresponse()
resp.read()
conn.close()
print(json.dumps({'actions': []}))
"#,
    )
    .expect("write quota_slot.py");

    let multi_child = multi.spawn();
    wait_for("agent 1 quiesced by referee usage limit", || {
        multi
            .events_named("agent_quiesced")
            .iter()
            .any(|ev| ev["agent"] == 1)
    });
    a1_quiesced.store(true, Ordering::SeqCst);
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
    let checks = multi.events_named("referee_check");
    assert!(
        checks
            .iter()
            .any(|ev| ev["agent"] == 1 && ev["status"] == "error"),
        "{checks:?}"
    );
    assert!(
        checks.iter().all(|ev| ev["agent"] != 2),
        "exhausted pinned referee_model must stay disabled for agent 2: {checks:?}"
    );
    let _ = or_port;
}
