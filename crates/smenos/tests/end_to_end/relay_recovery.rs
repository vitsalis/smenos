use super::*;

#[test]
fn relay_single_direction_mounts_live_record_seeds_leg_one_and_live_replace_and_preserves_seed_hint_on_continue()
 {
    let swarm = Swarm::new(&[r#"
if [ -e "$PACKAGE/part2-continue" ]; then
    cp "$session/task.md" "$session/home/part2_task"
    cat "$session"/inbox/*-continues.md > "$session/home/part2_inbox"
    exit 1
elif [ -e "$PACKAGE/after-replace" ]; then
    ls "$SMENOS_RUN" | sort > "$session/home/leg2_seen_run"
    ls -A | sort > "$session/home/leg2_work_files"
    if [ -f answer ]; then
        cp answer "$session/home/leg2_seeded_answer"
    fi
    cp "$session/task.md" "$session/home/leg2_task"
    cat "$session"/inbox/*-modified.md > "$session/home/leg2_inbox" 2>/dev/null || true
    touch "$session/home/leg2_ready"
    idle
else
    ls "$SMENOS_RUN" | sort > "$session/home/leg1_seen_run"
    if [ -e "$SMENOS_RUN/record" ]; then
        echo PRESENT > "$session/home/leg1_record_mount"
    else
        echo ABSENT > "$session/home/leg1_record_mount"
    fi
    ls -A | sort > "$session/home/leg1_work_files"
    if [ -f answer ]; then
        cp answer "$session/home/leg1_seeded_answer"
    fi
    cp "$session/task.md" "$session/home/leg1_task"
    echo 20 > answer
    n=$(submit answer)
    await judged "$n"
    touch "$session/home/leg1_ready"
    idle
fi
"#])
    .starting_record("50\n")
    .with("sandbox", json!("bwrap"))
    .with("minutes", json!(2.0))
    .with(
        "relay",
        json!({
            "leg_budget_dollars": 10.0,
        }),
    );

    let mut child = swarm.spawn();
    wait_for("leg 1 ready and submission settled", || {
        swarm.run.join("agents/1/home/leg1_ready").exists()
            && swarm.run.join("control.sock").exists()
    });

    let leg1_seen_run = read(&swarm.run.join("agents/1/home/leg1_seen_run"));
    let leg1_record_mount = read(&swarm.run.join("agents/1/home/leg1_record_mount"));
    let leg1_work_files = read(&swarm.run.join("agents/1/home/leg1_work_files"));
    let leg1_seeded_answer = swarm
        .run
        .join("agents/1/home/leg1_seeded_answer")
        .exists()
        .then(|| read(&swarm.run.join("agents/1/home/leg1_seeded_answer")));
    let leg1_task = read(&swarm.run.join("agents/1/home/leg1_task"));
    let host_record_after_leg1: Value =
        serde_json::from_str(&read(&swarm.run.join("record/record.json")))
            .expect("host record.json");

    std::fs::write(swarm.package.join("after-replace"), "").expect("mark after-replace");
    let rep = swarm
        .command("replace")
        .args(["1", "--message", "Fresh replaced leg"])
        .output()
        .expect("live replace agent 1");
    assert!(
        rep.status.success(),
        "{}",
        String::from_utf8_lossy(&rep.stderr)
    );

    wait_for("replaced leg 2 ready", || {
        swarm.run.join("agents/1/home/leg2_ready").exists()
    });

    let leg2_seen_run = read(&swarm.run.join("agents/1/home/leg2_seen_run"));
    let leg2_work_files = read(&swarm.run.join("agents/1/home/leg2_work_files"));
    let leg2_seeded_answer = swarm
        .run
        .join("agents/1/home/leg2_seeded_answer")
        .exists()
        .then(|| read(&swarm.run.join("agents/1/home/leg2_seeded_answer")));
    let leg2_task = read(&swarm.run.join("agents/1/home/leg2_task"));
    let leg2_inbox = read(&swarm.run.join("agents/1/home/leg2_inbox"));

    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    assert_eq!(leg1_seen_run, "agents\nbin\nrecord\nsubmit\n");
    assert_eq!(leg1_record_mount, "PRESENT\n");
    assert_eq!(leg1_work_files, "answer\n");
    assert_eq!(leg1_seeded_answer.as_deref(), Some("50\n"));
    assert!(
        leg1_task.contains(
            "- Your working directory was seeded with the current record files (measure: 50)."
        ),
        "{leg1_task}"
    );
    assert!(leg1_task.contains("read-only in"), "{leg1_task}");
    assert_eq!(host_record_after_leg1, json!({ "id": 1, "measure": 20.0 }));
    assert_eq!(read(&swarm.run.join("record/answer")), "20\n");

    assert_eq!(leg2_seen_run, "agents\nbin\nrecord\nsubmit\n");
    assert_eq!(leg2_work_files, "answer\n");
    assert_eq!(leg2_seeded_answer.as_deref(), Some("20\n"));
    assert_eq!(leg2_inbox, "Fresh replaced leg\n");
    assert!(
        leg2_task.contains(
            "- Your working directory was seeded with the current record files (measure: 20)."
        ),
        "{leg2_task}"
    );
    assert!(leg2_task.contains("read-only in"), "{leg2_task}");

    std::fs::write(swarm.package.join("part2-continue"), "").expect("mark part 2");
    swarm.continued("agents_ended");
    assert_eq!(
        read(&swarm.run.join("agents/1/home/part2_inbox")),
        "The run continues.\n"
    );
    let part2_task = read(&swarm.run.join("agents/1/home/part2_task"));
    assert!(
        part2_task.contains(
            "- Your working directory was seeded with the current record files (measure: 20)."
        ),
        "{part2_task}"
    );
    assert!(part2_task.contains("read-only in"), "{part2_task}");

    let non_relay = Swarm::new(&[r#"
ls "$SMENOS_RUN" | sort > "$session/home/seen_run"
cp "$SMENOS_RUN/record/record.json" "$session/home/seen_record.json"
cp "$session/task.md" "$session/home/seen_task"
exit 1
"#])
    .starting_record("50\n")
    .with("sandbox", json!("bwrap"));
    non_relay.ended_failed("agents_ended");
    assert_eq!(
        read(&non_relay.run.join("agents/1/home/seen_run")),
        "agents\nbin\nrecord\nsubmit\n"
    );
    assert!(
        read(&non_relay.run.join("agents/1/home/seen_task")).contains("read-only in"),
        "{}",
        read(&non_relay.run.join("agents/1/home/seen_task"))
    );

    let isolated_relay = Swarm::new(&[r#"
ls "$SMENOS_RUN" | sort > "$session/home/iso_seen_run"
cp answer "$session/home/iso_answer"
cp "$session/task.md" "$session/home/iso_task"
exit 1
"#])
    .starting_record("50\n")
    .with("sandbox", json!("bwrap"))
    .with("isolated", json!(true))
    .with("relay", json!({ "leg_budget_dollars": 10.0 }));
    isolated_relay.ended_failed("agents_ended");
    assert_eq!(
        read(&isolated_relay.run.join("agents/1/home/iso_seen_run")),
        "agents\nbin\nsubmit\n"
    );
    assert_eq!(
        read(&isolated_relay.run.join("agents/1/home/iso_answer")),
        "50\n"
    );
    let iso_task = read(&isolated_relay.run.join("agents/1/home/iso_task"));
    assert!(
        iso_task.contains(
            "- Your working directory was seeded with the starting record files (measure: 50)."
        ),
        "{iso_task}"
    );
    assert!(!iso_task.contains("read-only in"), "{iso_task}");
}

#[test]
fn relay_idle_resumed_turn_defers_while_unsettled_resets_cleanly_and_preserves_zero_tool_backoff() {
    use std::sync::{Arc, Mutex};

    let calls = Arc::new(Mutex::new(0_usize));
    let calls_bg = Arc::clone(&calls);
    let (port, _seen) = spawn_concurrent_mock_model_server(move |body, _| {
        let mut guard = calls_bg.lock().expect("calls");
        *guard += 1;
        let call = *guard;
        drop(guard);

        let input_str = body["input"].to_string();
        let is_leg2 = input_str.contains("seeded with the current record files (measure: 12)");
        if is_leg2 {
            if !input_str.contains("LEG2_VERIFIED") {
                return (
                    200,
                    "text/event-stream",
                    openai_sse_bash_with_usage(
                        "l2_check",
                        "ls -A | sort > ../home/leg2_files && cp answer ../home/leg2_answer && echo LEG2_VERIFIED && touch ../home/leg2_verified",
                        200,
                        0,
                        50,
                    ),
                );
            }
            return (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l2_hold",
                    "until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    200,
                    0,
                    50,
                ),
            );
        }

        match call {
            1 => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "l1_sub",
                    "printf 'hold sub1 12\\n' > answer && submit answer > ../home/l1_num && echo stale > scratch.txt && until [ -e \"$PACKAGE/started-sub1\" ]; do sleep 0.02; done",
                    200,
                    0,
                    50,
                ),
            ),
            2 => (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Submitted sub1, ending turn 1.", 250, 0, 30),
            ),
            3 => (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Still waiting while sub1 unsettled.", 280, 0, 30),
            ),
            4 => (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Sub1 settled, nothing left to try.", 320, 0, 30),
            ),
            _ => (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "unexpected_l1",
                    "touch ../home/unexpected_leg1_continue && until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    350,
                    0,
                    30,
                ),
            ),
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with_continue_wait(Some(1))
        .with("sandbox", json!("bwrap"))
        .with("minutes", json!(5.0))
        .with("context_window_tokens", json!(100_000))
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 50.0,
                "referee_interval_seconds": 3600,
            }),
        );
    write_valid_openai_auth(&swarm);

    let mut child = swarm.spawn();
    wait_for(
        "resumed 0-tool-call turn exited while sub1 still held in judge",
        || {
            swarm.package.join("started-sub1").exists()
                && swarm.events_named("agent_exit").len() >= 2
        },
    );
    let resets_while_unsettled = swarm.events_named("leg_reset").len();

    std::fs::write(swarm.package.join("open-sub1"), "").expect("release sub1");
    wait_for(
        "leg 2 started via idle_turn or unexpected leg 1 turn",
        || {
            swarm.run.join("agents/1/home/leg2_verified").exists()
                || swarm
                    .run
                    .join("agents/1/home/unexpected_leg1_continue")
                    .exists()
        },
    );

    let unexpected = swarm
        .run
        .join("agents/1/home/unexpected_leg1_continue")
        .exists();
    signal(&child, "TERM");
    exited(&mut child);
    swarm.wait_end("interrupted");

    assert_eq!(
        resets_while_unsettled, 0,
        "idle_turn reset must defer while submission is unsettled"
    );
    assert!(
        !unexpected,
        "resumed 0-tool-call turn without unsettled submission must reset leg via idle_turn"
    );
    let resets = swarm.events_named("leg_reset");
    assert_eq!(resets.len(), 1);
    assert_eq!(resets[0]["from_leg"], 1);
    assert_eq!(resets[0]["leg"], 2);
    assert_eq!(resets[0]["reason"], "idle_turn");
    assert_eq!(
        read(&swarm.run.join("agents/1/home/leg2_files")),
        "answer\n"
    );
    assert_eq!(
        read(&swarm.run.join("agents/1/home/leg2_answer")),
        "hold sub1 12\n"
    );

    let refusal_calls = Arc::new(Mutex::new(0_usize));
    let refusal_bg = Arc::clone(&refusal_calls);
    let (refusal_port, _rseen) = spawn_concurrent_mock_model_server(move |_body, _| {
        let mut guard = refusal_bg.lock().expect("refusal_calls");
        *guard += 1;
        let c = *guard;
        drop(guard);
        if c <= 3 {
            (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("I cannot assist with that request.", 100, 0, 20),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "rec_1",
                    "touch ../home/leg2_recovered && until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    100,
                    0,
                    20,
                ),
            )
        }
    });

    let refusal_swarm = configure_real_agent(Swarm::new(&["exit 1"]), refusal_port)
        .with_continue_wait(Some(1))
        .with("sandbox", json!("bwrap"))
        .with("minutes", json!(5.0))
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 50.0,
                "referee_interval_seconds": 3600,
            }),
        );
    write_valid_openai_auth(&refusal_swarm);

    let mut rchild = refusal_swarm.spawn();
    wait_for("3 zero-tool exits across idle_turn reset", || {
        refusal_swarm.events_named("agent_exit").len() >= 3
    });
    signal(&rchild, "TERM");
    exited(&mut rchild);
    refusal_swarm.wait_end("interrupted");

    let r_resets = refusal_swarm.events_named("leg_reset");
    assert_eq!(r_resets.len(), 1);
    assert_eq!(r_resets[0]["reason"], "idle_turn");
    let wait_seq: Vec<u64> = refusal_swarm
        .events_named("agent_exit")
        .iter()
        .take(3)
        .map(|e| e["wait_seconds"].as_u64().expect("wait_seconds"))
        .collect();
    assert_eq!(wait_seq, vec![1, 2, 4]);

    let cont_calls = Arc::new(Mutex::new(0_usize));
    let cont_bg = Arc::clone(&cont_calls);
    let (cont_port, _cseen) = spawn_concurrent_mock_model_server(move |_body, _| {
        let mut guard = cont_bg.lock().expect("cont_calls");
        *guard += 1;
        let c = *guard;
        drop(guard);
        if c == 1 {
            (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Nothing further on continued leg.", 100, 0, 20),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_bash_with_usage(
                    "leg3_ok",
                    "touch ../home/leg3_started && until [ -e \"$PACKAGE/never-open\" ]; do sleep 0.05; done",
                    100,
                    0,
                    20,
                ),
            )
        }
    });
    let refusal_swarm = refusal_swarm.with(
        "api_base",
        json!(format!("http://127.0.0.1:{cont_port}/v1")),
    );
    wait_for("leg 2 session exists before continue", || {
        refusal_swarm
            .run
            .join("agents/1/home/leg2_recovered")
            .exists()
            || refusal_swarm.run.join("agents/1/task.md").exists()
    });
    let mut cchild = refusal_swarm.start("continue");
    wait_for("continued mid-leg 0-tool-call turn reset to leg 3", || {
        refusal_swarm
            .run
            .join("agents/1/home/leg3_started")
            .exists()
    });
    signal(&cchild, "TERM");
    exited(&mut cchild);
    wait_for("second end event", || {
        refusal_swarm.events_named("end").len() == 2
    });

    let all_resets = refusal_swarm.events_named("leg_reset");
    assert_eq!(all_resets.len(), 2);
    assert_eq!(all_resets[1]["from_leg"], 2);
    assert_eq!(all_resets[1]["leg"], 3);
    assert_eq!(all_resets[1]["reason"], "idle_turn");
}

#[test]
fn leg_reset_and_replace_preserve_checkpoint_consistency_across_live_status_and_mid_reset_crashes()
{
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering},
    };

    let worker = r#"
prev=0
if [ -f "$session/home/seen_marker" ]; then
    leg=$(cat "$session/home/seen_marker")
else
    if [ -f "$PACKAGE/leg_seq" ]; then
        prev=$(cat "$PACKAGE/leg_seq")
    fi
    leg=$((prev + 1))
    echo "$leg" > "$PACKAGE/leg_seq"
    echo "$leg" > "$session/home/seen_marker"
fi

if [ "$leg" = "1" ] && [ ! -e "$PACKAGE/part2" ]; then
    printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    touch "$session/home/p1_ready"
    idle
elif [ "$leg" = "1" ]; then
    d=1
    while [ "$d" -le 25 ]; do
        mkdir -p "tree_$d"
        f=1
        while [ "$f" -le 80 ]; do
            : > "tree_$d/f_$f"
            f=$((f + 1))
        done
        d=$((d + 1))
    done
    touch "$session/home/p2_tree_ready"
    await test -e "$PACKAGE/trigger_leg1_reset"
    printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    idle
elif [ "$leg" = "2" ]; then
    d=1
    while [ "$d" -le 25 ]; do
        mkdir -p "rep_tree_$d"
        f=1
        while [ "$f" -le 80 ]; do
            : > "rep_tree_$d/f_$f"
            f=$((f + 1))
        done
        d=$((d + 1))
    done
    printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    touch "$session/home/l2_ready"
    idle
elif [ "$leg" = "3" ]; then
    echo "stale_leg3" > stale_from_leg3
    printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    touch "$session/home/l3_ready"
    idle
else
    if [ -e stale_from_leg3 ]; then
        echo "LEAKED_LEG3" > "$session/home/leaked_leg3"
        exit 9
    fi
    printf '{"event":"model","at":%s,"input_tokens":500000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    touch "$session/home/l4_done"
    exit 1
fi
"#;

    let swarm = Swarm::new(&[worker])
        .with("minutes", json!(2.0))
        .with("budget_dollars", json!(50.0))
        .with("context_window_tokens", json!(2_000_000))
        .with(
            "prices",
            json!({ "input": 2.0, "cached_input": 0.0, "output": 0.0 }),
        )
        .with("relay", json!({ "leg_budget_dollars": 3.5 }));

    let mut p1 = swarm.spawn();
    wait_for("part 1 leg 1 recorded 1M tokens", || {
        swarm.run.join("agents/1/home/p1_ready").exists()
    });
    signal(&p1, "TERM");
    exited(&mut p1);
    swarm.wait_end("interrupted");

    std::fs::write(swarm.package.join("part2"), "").expect("mark part2");
    let mut p2 = swarm.start("continue");
    wait_for("part 2 resumed leg 1 and built work tree", || {
        swarm.run.join("agents/1/home/p2_tree_ready").exists()
            && swarm.run.join("control.sock").exists()
    });

    let stop_poller = Arc::new(AtomicBool::new(false));
    let poll_count = Arc::new(AtomicUsize::new(0));
    let poller_errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let run_dir = swarm.run.clone();
    let stop_bg = Arc::clone(&stop_poller);
    let count_bg = Arc::clone(&poll_count);
    let errors_bg = Arc::clone(&poller_errors);

    let poller = std::thread::spawn(move || {
        let mut max_seen = 0.0_f64;
        while !stop_bg.load(AtomicOrdering::Relaxed) {
            let out = swarm_command()
                .arg("status")
                .arg(&run_dir)
                .output()
                .expect("run swarm status");
            count_bg.fetch_add(1, AtomicOrdering::Relaxed);
            if !out.status.success() {
                errors_bg
                    .lock()
                    .expect("lock errors")
                    .push(String::from_utf8_lossy(&out.stderr).into_owned());
                break;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let spend_line = stdout
                .lines()
                .find(|line| line.starts_with("spend\t$"))
                .unwrap_or_default();
            let raw_dollars = spend_line
                .strip_prefix("spend\t$")
                .and_then(|rest| rest.split(' ').next())
                .unwrap_or("0");
            let parsed: f64 = raw_dollars.parse().unwrap_or(-1.0);
            if parsed < max_seen - 1e-6 || parsed > 8.0 + 1e-6 {
                errors_bg.lock().expect("lock errors").push(format!(
                    "non-monotonic or double-counted spend ${parsed:.2} (max_seen=${max_seen:.2}):\n{stdout}"
                ));
                break;
            }
            max_seen = max_seen.max(parsed);
        }
    });

    wait_for("status poller running", || {
        poll_count.load(AtomicOrdering::Relaxed) >= 3
    });
    std::fs::write(swarm.package.join("trigger_leg1_reset"), "").expect("trigger leg 1 reset");
    wait_for("leg 2 started and ready after leg_budget reset", || {
        swarm.events_named("leg_reset").len() == 1
            && swarm.run.join("agents/1/home/l2_ready").exists()
    });

    let rep_out = swarm
        .command("replace")
        .arg("1")
        .output()
        .expect("live replace agent 1");
    assert!(
        rep_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_out.stderr)
    );
    wait_for("leg 3 started and ready after live replace", || {
        swarm.events_named("agent_replaced").len() == 1
            && swarm.run.join("agents/1/home/l3_ready").exists()
    });

    let polls_before_stop = poll_count.load(AtomicOrdering::Relaxed);
    wait_for("status poller ran after leg 3 ready", || {
        poll_count.load(AtomicOrdering::Relaxed) > polls_before_stop + 2
            || !poller_errors.lock().expect("lock errors").is_empty()
    });
    stop_poller.store(true, AtomicOrdering::Relaxed);
    poller.join().expect("join status poller");

    signal(&p2, "TERM");
    exited(&mut p2);
    wait_for("part 2 end event", || swarm.events_named("end").len() == 2);
    assert_eq!(swarm.last_end()["reason"], "interrupted");

    let recorded_errors = poller_errors.lock().expect("lock errors").clone();
    assert!(
        recorded_errors.is_empty(),
        "concurrent swarm status failed during reset/replace: {recorded_errors:?}"
    );

    assert!(swarm.work(1, "stale_from_leg3").exists());
    let journal_path = swarm.run.join("journal.jsonl");
    let full_journal = read(&journal_path);
    let mut lines: Vec<&str> = full_journal.lines().collect();
    let popped = lines.pop().expect("pop end line");
    assert!(popped.contains("\"event\":\"end\""), "{popped}");

    let crashed_leg_reset = json!({
        "event": "leg_reset",
        "at": 4102444800_u64,
        "agent": 1,
        "from_leg": 3,
        "leg": 4,
        "reason": "leg_budget",
        "model": "model-under-test",
        "prices": { "input": 2.0, "cached_input": 0.0, "output": 0.0 },
        "input_tokens": 1_000_000,
        "cached_input_tokens": 0,
        "output_tokens": 0,
        "dollars": 2.0,
        "new_epoch": {
            "agent": 1,
            "model": "model-under-test",
            "prices": { "input": 2.0, "cached_input": 0.0, "output": 0.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0
        },
        "trace_offset": 0
    })
    .to_string();
    lines.push(&crashed_leg_reset);
    std::fs::write(&journal_path, format!("{}\n", lines.join("\n")))
        .expect("write simulated mid-reset crashed journal");

    let leftover_quarantine = swarm.run.join("agents/cleanup-99999-0/locked_sub");
    std::fs::create_dir_all(&leftover_quarantine).expect("create leftover quarantine");
    std::fs::write(leftover_quarantine.join("item"), "trash").expect("write trash");
    std::fs::set_permissions(&leftover_quarantine, std::fs::Permissions::from_mode(0o000))
        .expect("lock quarantine subdir");

    let crashed_status = swarm.status();
    assert!(
        crashed_status.contains("run\tcrashed\n"),
        "{crashed_status}"
    );
    assert!(
        crashed_status.contains("\nspend\t$8.00 / $50.00\n"),
        "crashed mid-reset status must not double-count stale leg-3 journal: {crashed_status}"
    );
    assert!(
        crashed_status.contains("legs\tagent 1: leg 4 (2 resets)\n"),
        "{crashed_status}"
    );

    let drain_out = swarm.command("drain").output().expect("run swarm drain");
    assert!(
        drain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    assert!(
        swarm.work(1, "stale_from_leg3").exists(),
        "swarm drain must not mutate stale session directory"
    );
    assert_eq!(swarm.last_end()["spend_dollars"], 8.0);

    swarm.continued("agents_ended");
    assert!(!swarm.run.join("agents/1/home/leaked_leg3").exists());
    assert!(swarm.run.join("agents/1/home/l4_done").exists());
    assert!(!swarm.run.join("agents/cleanup-99999-0").exists());
    assert_eq!(swarm.last_end()["spend_dollars"], 9.0);
    let final_status = swarm.status();
    assert!(
        final_status.contains("\nspend\t$9.00 / $50.00\n"),
        "{final_status}"
    );
}

#[test]
fn relay_hard_cap_waits_for_unsettled_submission_blocks_same_leg_restarts_and_recovers_continue() {
    let worker = r#"
if [ -f "$session/home/my_leg" ]; then
    leg=$(cat "$session/home/my_leg")
else
    prev=0
    if [ -f "$PACKAGE/spawn_seq" ]; then
        prev=$(cat "$PACKAGE/spawn_seq")
    fi
    leg=$((prev + 1))
    echo "$leg" > "$PACKAGE/spawn_seq"
    echo "$leg" > "$session/home/my_leg"
fi
echo "$leg" >> "$PACKAGE/starts"

if [ "$leg" = "1" ]; then
    if [ ! -f "$session/home/leg1_turn1_done" ]; then
        touch "$session/home/leg1_turn1_done"
        printf '{"event":"model","at":%s,"input_tokens":49999,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
        exit 0
    fi
    printf '{"event":"model","at":%s,"input_tokens":1,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    exit 1
elif [ "$leg" = "2" ]; then
    printf 'hold c2 5\n' > answer
    submit answer > /dev/null
    await test -e "$PACKAGE/started-c2"
    now=$(date +%s)
    printf '{"event":"model","at":%s,"input_tokens":101000,"cached_input_tokens":101000,"output_tokens":0}\n{"event":"model","at":%s,"input_tokens":0,"cached_input_tokens":0,"output_tokens":0}\n' "$now" "$now" >> "$session/journal.jsonl"
    idle
elif [ "$leg" = "3" ]; then
    if [ -e "$PACKAGE/part2_exceeded" ]; then
        echo "ESCAPED_LEG3" > "$PACKAGE/leg3_escaped"
        exit 9
    fi
    cp answer "$session/home/leg3_seeded_answer"
    printf '{"event":"model","at":%s,"input_tokens":0,"cached_input_tokens":0,"output_tokens":7000}\n' "$(date +%s)" >> "$session/journal.jsonl"
    touch "$session/home/leg3_ready"
    idle
elif [ "$leg" = "4" ]; then
    if [ -e "$PACKAGE/part3_inbox_check" ]; then
        ls -a "$session/inbox" > "$session/home/leg4_inbox_list"
        touch "$session/home/leg4_checked_inbox"
        exit 1
    fi
    if [ -e unseeded_trash ]; then
        echo "LEAKED_UNSEEDED_TRASH" > "$session/home/leaked_unseeded"
        exit 9
    fi
    cp answer "$session/home/leg4_seeded_answer"
    touch "$session/home/leg4_ready"
    idle
else
    exit 1
fi
"#;

    let swarm = Swarm::new(&[worker])
        .allow_restarts()
        .starting_record("50\n")
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0))
        .with("context_window_tokens", json!(100_000))
        .with(
            "prices",
            json!({ "input": 9.2, "cached_input": 0.5, "output": 2.0 }),
        )
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 0.46,
                "referee_interval_seconds": 3600,
            }),
        );

    let mut p1 = swarm.spawn();
    wait_for(
        "leg 1 reset via exact IEEE-754 leg_budget and leg 2 submitted c2 and hit peak context cap",
        || {
            swarm.events_named("leg_reset").len() == 1
                && swarm.package.join("started-c2").exists()
                && std::fs::read_to_string(swarm.run.join("agents/1/journal.jsonl"))
                    .is_ok_and(|s| s.contains("101000"))
        },
    );
    assert_eq!(swarm.events_named("leg_reset")[0]["from_leg"], 1);
    assert_eq!(swarm.events_named("leg_reset")[0]["reason"], "leg_budget");
    assert_eq!(swarm.events_named("leg_reset")[0]["input_tokens"], 50_000);
    assert_eq!(
        swarm.events_named("leg_reset").len(),
        1,
        "leg 2 must wait for unsettled c2 to settle before resetting"
    );

    std::fs::write(swarm.package.join("open-c2"), "").expect("release c2");
    wait_for(
        "leg 2 settled c2, reset via peak context_window, and seeded leg 3 with winning record 5",
        || swarm.run.join("agents/1/home/leg3_ready").exists(),
    );
    signal(&p1, "TERM");
    exited(&mut p1);
    swarm.wait_end("interrupted");

    assert_eq!(
        read(&swarm.package.join("starts")),
        "1\n1\n2\n3\n",
        "49999 tokens allowed continuation on leg 1, exact 50000 reset immediately without same-leg restart"
    );
    assert_eq!(swarm.events_named("leg_reset").len(), 2);
    assert_eq!(swarm.events_named("leg_reset")[1]["from_leg"], 2);
    assert_eq!(swarm.events_named("leg_reset")[1]["leg"], 3);
    assert_eq!(
        swarm.events_named("leg_reset")[1]["reason"],
        "context_window"
    );
    assert_eq!(
        read(&swarm.run.join("agents/1/home/leg3_seeded_answer")),
        "hold c2 5\n"
    );

    std::fs::write(swarm.package.join("part2_exceeded"), "").expect("mark part 2");
    let swarm = swarm
        .with(
            "prices",
            json!({ "input": 0.0, "cached_input": 0.0, "output": 100.0 }),
        )
        .with(
            "relay",
            json!({
                "leg_budget_dollars": 0.01,
                "referee_interval_seconds": 3600,
            }),
        );
    let mut p2 = swarm.start("continue");
    wait_for("part 2 immediately reset exceeded leg 3 into leg 4", || {
        swarm.run.join("agents/1/home/leg4_ready").exists()
    });
    signal(&p2, "TERM");
    exited(&mut p2);
    wait_for("part 2 end", || swarm.events_named("end").len() == 2);
    assert!(!swarm.package.join("leg3_escaped").exists());
    assert_eq!(swarm.events_named("leg_reset").len(), 3);
    assert_eq!(swarm.events_named("leg_reset")[2]["from_leg"], 3);
    assert_eq!(swarm.events_named("leg_reset")[2]["leg"], 4);
    assert_eq!(swarm.events_named("leg_reset")[2]["reason"], "leg_budget");

    let orphan_agent_q = swarm.run.join("agents/cleanup-77777-0");
    std::fs::create_dir_all(&orphan_agent_q).expect("create agent quarantine");
    let orphan_spool_q = swarm.run.join("submit/cleanup-55555-0");
    std::fs::create_dir_all(&orphan_spool_q).expect("create submit quarantine");
    std::fs::write(
        swarm.run.join("agents/1/inbox/.smenos-tmp-88888-0"),
        "abandoned on crash",
    )
    .expect("plant abandoned inbox temp");
    std::fs::write(swarm.package.join("part3_inbox_check"), "").expect("mark part 3");
    let swarm = swarm.with(
        "relay",
        json!({
            "leg_budget_dollars": 5.0,
            "referee_interval_seconds": 3600,
        }),
    );
    swarm.continued("agents_ended");
    assert!(!orphan_agent_q.exists());
    assert!(!orphan_spool_q.exists());
    assert!(
        !read(&swarm.run.join("agents/1/home/leg4_inbox_list")).contains(".smenos-tmp-"),
        "continue must sweep abandoned .smenos-tmp-* inbox files"
    );

    let orphan_q2 = swarm.run.join("submit/cleanup-66666-0");
    std::fs::create_dir_all(&orphan_q2).expect("create submit quarantine 2");
    swarm.replace(1);
    assert!(!orphan_q2.exists());
    assert!(!swarm.run.join("agents/1").exists());
    assert_eq!(read(&swarm.run.join("agents/.leg-1")), "unseeded\n");

    let unseeded_work = swarm.run.join("agents/1/work");
    std::fs::create_dir_all(&unseeded_work).expect("create unseeded work");
    std::fs::write(unseeded_work.join("unseeded_trash"), "stale").expect("write trash");
    swarm.continued("agents_ended");
    assert!(!swarm.run.join("agents/1/home/leaked_unseeded").exists());
    assert_eq!(read(&swarm.run.join("agents/.leg-1")), "5\n");
}
