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
    cat "$SMENOS_BATON/answer" > "$session/home/leg2_baton_answer"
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
    cat "$SMENOS_BATON/answer" > "$session/home/leg1_baton_answer"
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
    .with("leg_dollars", json!(10.0));

    let mut child = swarm.spawn();
    wait_for("leg 1 ready and submission settled", || {
        swarm.run.join("agents/1/home/leg1_ready").exists()
            && swarm.run.join("control.sock").exists()
    });

    let leg1_seen_run = read(&swarm.run.join("agents/1/home/leg1_seen_run"));
    let leg1_baton_answer = read(&swarm.run.join("agents/1/home/leg1_baton_answer"));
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

    swarm.public_gate("after-replace", "");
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
    let leg2_baton_answer = read(&swarm.run.join("agents/1/home/leg2_baton_answer"));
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

    assert_eq!(leg1_seen_run, "agents\nbin\nsubmit\n");
    assert_eq!(leg1_baton_answer, "50\n");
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

    assert_eq!(leg2_seen_run, "agents\nbin\nsubmit\n");
    assert_eq!(leg2_baton_answer, "20\n");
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

    swarm.public_gate("part2-continue", "");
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
}

#[test]
fn relay_idle_resumed_turn_defers_while_unsettled_and_preserves_zero_tool_backoff() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering as AtomicOrdering},
    };

    let turn3_reached = Arc::new(AtomicBool::new(false));
    let release_turn3 = Arc::new(AtomicBool::new(false));
    let turn3_reached_bg = Arc::clone(&turn3_reached);
    let release_turn3_bg = Arc::clone(&release_turn3);
    let (port, seen) = spawn_concurrent_mock_model_server(move |_body, index| match index {
        0 => (
            200,
            "text/event-stream",
            openai_sse_bash_with_usage(
                "l1_sub",
                "printf 'hold sub1 12\\n' > answer && submit answer > /dev/null && echo keep_me > scratch.txt && until [ -e \"$PACKAGE/started-sub1\" ]; do sleep 0.02; done",
                200,
                50,
            ),
        ),
        1 => (
            200,
            "text/event-stream",
            openai_sse_message_with_usage("Submitted sub1, ending turn 1.", 250, 30),
        ),
        2 => (
            200,
            "text/event-stream",
            openai_sse_message_with_usage("Still waiting while sub1 unsettled.", 280, 30),
        ),
        _ => {
            turn3_reached_bg.store(true, AtomicOrdering::SeqCst);
            while !release_turn3_bg.load(AtomicOrdering::SeqCst) {
                pause_poll();
            }
            (
                200,
                "text/event-stream",
                openai_sse_message_with_usage("Sub1 settled, nothing left to try.", 320, 30),
            )
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with_continue_wait(Some(1))
        .with("sandbox", json!("bwrap"))
        .with("minutes", json!(5.0))
        .with("budget_dollars", json!(50.0))
        .with("leg_dollars", json!(50.0));
    write_valid_openai_auth(&swarm);

    let child = swarm.spawn();
    wait_for(
        "turn 3 started while sub1 is still held in judge (proving turn 2 deferred stall)",
        || {
            swarm.package.join("started-sub1").exists()
                && turn3_reached.load(AtomicOrdering::SeqCst)
                && swarm.events_named("agent_start").len() == 3
        },
    );
    assert!(
        swarm.events_named("end").is_empty(),
        "run must not end with stalled while sub1 is unsettled"
    );
    assert!(
        swarm.status().starts_with("run\trunning\n"),
        "run must remain running while sub1 is unsettled"
    );

    std::fs::write(swarm.package.join("open-sub1"), "").expect("release sub1");
    wait_for("sub1 settled on host", || {
        swarm.run.join("results/1/1.json").exists()
    });
    release_turn3.store(true, AtomicOrdering::SeqCst);

    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "stalled");
    assert_eq!(swarm.events_named("agent_start").len(), 3);
    assert_eq!(seen.lock().expect("seen").len(), 4);
    assert!(
        swarm.events_named("leg_reset").is_empty(),
        "exit 0 must never wipe workspace via leg_reset"
    );
    assert_eq!(read(&swarm.work(1, "scratch.txt")), "keep_me\n");
    let agent_exits = swarm.events_named("agent_exit");
    assert_eq!(agent_exits.len(), 3, "{agent_exits:?}");
    let w1 = agent_exits[0]["wait_seconds"].as_u64();
    let w2 = agent_exits[1]["wait_seconds"]
        .as_u64()
        .expect("turn 2 wait_seconds");
    let w3 = agent_exits[2]["wait_seconds"]
        .as_u64()
        .expect("turn 3 wait_seconds");
    match w1 {
        Some(1) => assert_eq!((w2, w3), (2, 1), "{agent_exits:?}"),
        None => assert_eq!((w2, w3), (1, 1), "{agent_exits:?}"),
        other => panic!("unexpected turn 1 wait_seconds {other:?}: {agent_exits:?}"),
    }
}

#[test]
fn leg_reset_and_replace_preserve_checkpoint_consistency_across_live_status_and_mid_reset_crashes()
{
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering},
    };

    let worker = r#"
make_tree() {
    d=1
    while [ "$d" -le 25 ]; do
        mkdir -p "${1}_$d"
        f=1
        while [ "$f" -le 80 ]; do
            : > "${1}_$d/f_$f"
            f=$((f + 1))
        done
        d=$((d + 1))
    done
}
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
    make_tree tree
    touch "$session/home/p2_tree_ready"
    await test -e "$PACKAGE/trigger_leg1_reset"
    printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    idle
elif [ "$leg" = "2" ]; then
    make_tree rep_tree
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
        .with("leg_dollars", json!(3.5));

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
            let Some(spend_line) = stdout.lines().find(|line| line.starts_with("spend\t$")) else {
                errors_bg
                    .lock()
                    .expect("lock errors")
                    .push(format!("missing spend line in status:\n{stdout}"));
                break;
            };
            let Some(raw_dollars) = spend_line
                .strip_prefix("spend\t$")
                .and_then(|rest| rest.split(' ').next())
            else {
                errors_bg
                    .lock()
                    .expect("lock errors")
                    .push(format!("malformed spend line {spend_line:?}:\n{stdout}"));
                break;
            };
            let Ok(parsed) = raw_dollars.parse::<f64>() else {
                errors_bg.lock().expect("lock errors").push(format!(
                    "unparseable spend {raw_dollars:?} in {spend_line:?}:\n{stdout}"
                ));
                break;
            };
            if parsed < max_seen - 1e-6 || parsed > 8.0 + 1e-6 {
                errors_bg.lock().expect("lock errors").push(format!(
                    "non-monotonic or double-counted spend ${parsed:.2} (max_seen=${max_seen:.2}):\n{stdout}"
                ));
                break;
            }
            max_seen = max_seen.max(parsed);
        }
        max_seen
    });

    wait_for("status poller running", || {
        poll_count.load(AtomicOrdering::Relaxed) >= 3
    });
    std::fs::write(swarm.package.join("trigger_leg1_reset"), "").expect("trigger leg 1 reset");
    wait_for("leg 2 started and ready after leg_budget reset", || {
        swarm.events_named("leg_reset").len() == 1
            && swarm.run.join("agents/1/home/l2_ready").exists()
    });

    swarm.replace(1);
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
    let max_polled_spend = poller.join().expect("join status poller");
    assert!(
        (max_polled_spend - 8.0).abs() < 1e-6,
        "expected status poller to observe $8.00 after leg 3 ready, got ${max_polled_spend:.2}"
    );

    signal(&p2, "TERM");
    exited(&mut p2);
    wait_for("part 2 end event", || swarm.events_named("end").len() == 2);
    wait_for("part 2 supervisor lock released", || {
        std::fs::File::open(&swarm.run).is_ok_and(|file| file.try_lock_shared().is_ok())
    });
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
        exit 1
    fi
    touch "$session/home/leg4_ready"
    idle
else
    if [ -e unseeded_trash ]; then
        echo "LEAKED_UNSEEDED_TRASH" > "$session/home/leaked_unseeded"
        exit 9
    fi
    touch "$session/home/leg5_checked"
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
        .with("leg_dollars", json!(0.46));

    let mut p1 = swarm.spawn();
    wait_for(
        "leg 1 reset via exact IEEE-754 leg_budget and leg 2 deferred on agent_waiting_cap while c2 unsettled",
        || {
            swarm.events_named("leg_reset").len() == 1
                && swarm.package.join("started-c2").exists()
                && swarm.events_named("agent_waiting_cap").iter().any(|ev| {
                    ev["agent"] == 1 && ev["leg"] == 2 && ev["reason"] == "context_window"
                })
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
        .with("leg_dollars", json!(0.01));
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
    let swarm = swarm.with("leg_dollars", json!(5.0));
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
    assert!(
        swarm.run.join("agents/1/home/leg5_checked").exists(),
        "leg 5 unseeded workspace check must have run"
    );
    assert!(!swarm.run.join("agents/1/home/leaked_unseeded").exists());
    assert_eq!(read(&swarm.run.join("agents/.leg-1")), "5\n");
}

#[test]
fn custom_referee_stop_run_records_reason_on_referee_check_event() {
    let ref_script = r#"#!/bin/sh
printf '{"actions":[{"kind":"stop_run","reason":"diminishing returns on frontier"}]}\n'
"#;
    let swarm = Swarm::new(&[r#"
i=1
while [ "$i" -le 25 ]; do
    printf '{"event":"tool","at":1000,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
    i=$((i + 1))
done
idle
"#])
    .with("minutes", json!(5.0));

    let ref_dir = swarm.package.join("referee");
    std::fs::create_dir_all(&ref_dir).expect("create referee dir");
    let ref_path = ref_dir.join("run.sh");
    std::fs::write(&ref_path, ref_script).expect("write referee");
    std::fs::set_permissions(&ref_path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod referee");

    let swarm = swarm.manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "sandbox": "none",
            "command": JUDGE,
            "concurrency": 1,
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": 67108864,
        },
        "referee": {
            "command": "referee/run.sh",
            "sandbox": "none",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));

    swarm.ended("stalled");
    let checks = swarm.events_named("referee_check");
    assert!(!checks.is_empty());
    assert_eq!(
        checks[0]["diagnosis"],
        json!("diminishing returns on frontier"),
        "expected StopRun reason recorded on referee_check diagnosis: {checks:?}"
    );
}

#[test]
fn continue_after_offline_replace_and_grown_slot_preserves_proxy_usage_file() {
    let (port, _seen) = spawn_concurrent_mock_model_server(move |_body, _index| {
        (
            200,
            "text/event-stream",
            openai_sse_message_with_usage("done", 100, 10),
        )
    });

    let mut swarm = Swarm::new(&["exit 1"])
        .with("sandbox", json!("none"))
        .with("minutes", json!(0.1))
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
        .with("agents", json!(1));
    swarm.test_agent_program = None;

    swarm.ended("agents_finished");
    assert!(
        swarm.run.join("proxy-usage/1.json").is_file(),
        "part 1 builtin run must persist proxy-usage/1.json"
    );

    swarm.replace(1);
    assert!(!swarm.run.join("proxy-usage/1.json").exists());

    let mut swarm2 = swarm.with("agents", json!(2)).with("minutes", json!(5.0));
    let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gate_srv = std::sync::Arc::clone(&gate);
    let (hold_port, _hold_seen) = spawn_concurrent_mock_model_server(move |_body, _index| {
        while !gate_srv.load(Ordering::Relaxed) {
            std::thread::yield_now();
        }
        (
            200,
            "text/event-stream",
            openai_sse_message_with_usage("part2 done", 0, 0),
        )
    });
    swarm2 = swarm2.with(
        "api_base",
        json!(format!("http://127.0.0.1:{hold_port}/v1")),
    );
    swarm2.test_agent_program = None;

    let part2_child = swarm2.start("continue");
    wait_for("part 2 started and bound control socket", || {
        swarm2.run.join("control.sock").exists()
    });
    let has_usage_1 = swarm2.run.join("proxy-usage/1.json").is_file();
    let has_usage_2 = swarm2.run.join("proxy-usage/2.json").is_file();
    gate.store(true, Ordering::Relaxed);
    signal(&part2_child, "TERM");
    finished(part2_child);
    wait_for("part 2 ended", || swarm2.events_named("end").len() == 2);
    assert!(
        has_usage_1,
        "continue after offline replace must keep authoritative proxy-usage/1.json on disk before first model call"
    );
    assert!(
        has_usage_2,
        "continue with grown slot must keep authoritative proxy-usage/2.json on disk before first model call"
    );
}

#[test]
fn fallback_referee_slot_reenables_referee_disabled_when_agent_1_inactive() {
    let (port, _seen) = spawn_concurrent_mock_model_server(move |body, _index| {
        let model = body["model"].as_str().unwrap_or("");
        if model == "bad-referee-model" {
            (
                400,
                "application/json",
                json!({"error": {"message": "unknown model"}}).to_string(),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(
                    r#"{"decision":"CONTINUE","plateau_score":10,"diagnosis":"progressing"}"#,
                    100,
                    20,
                ),
            )
        }
    });

    let swarm = Swarm::new(&[
        "exit 1",
        r#"
printf '{"event":"tool","at":1000,"command":"true","exit":0}\n{"event":"tool","at":1001,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
idle
"#,
        r#"
printf '{"event":"tool","at":1000,"command":"true","exit":0}\n{"event":"tool","at":1001,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
await test -e "$ROOT/a3-second-burst"
printf '{"event":"tool","at":1002,"command":"true","exit":0}\n{"event":"tool","at":1003,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
idle
"#,
    ])
    .with("sandbox", json!("none"))
    .with("minutes", json!(5.0))
    .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
    .with(
        "referee",
        json!({ "kind": "plateau", "check_every_turns": 2 }),
    )
    .with(
        "agents",
        json!([
            { "name": "a1", "model": "bad-referee-model", "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 } },
            { "name": "a2", "model": "bad-referee-model", "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 } },
            { "name": "a3", "model": "bad-referee-model", "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 } }
        ]),
    );
    let mut swarm = swarm;
    swarm
        .config
        .as_object_mut()
        .expect("config object")
        .remove("model");
    swarm
        .config
        .as_object_mut()
        .expect("config object")
        .remove("prices");

    let child = swarm.spawn();
    wait_for(
        "agent 1 ended and agents 2 & 3 hit fatal referee errors",
        || {
            let checks = swarm.events_named("referee_check");
            swarm
                .events_named("agent_exit")
                .iter()
                .any(|ev| ev["agent"] == 1 && ev["then"] == "ended")
                && checks
                    .iter()
                    .any(|ev| ev["agent"] == 2 && ev["status"] == "fatal_error")
                && checks
                    .iter()
                    .any(|ev| ev["agent"] == 3 && ev["status"] == "fatal_error")
        },
    );

    let mod_out = swarm
        .command("modify")
        .args(["2", "--model", "good-referee-model"])
        .output()
        .expect("fix fallback referee slot agent 2");
    assert!(
        mod_out.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_out.stderr)
    );

    std::fs::write(swarm.root.join("a3-second-burst"), "").expect("trigger agent 3 burst");
    wait_for(
        "agent 3 referee re-enabled after fixing fallback slot agent 2",
        || {
            swarm
                .events_named("referee_check")
                .iter()
                .any(|ev| ev["agent"] == 3 && ev["status"] == "ok")
        },
    );

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
}

#[test]
fn draining_referee_finishing_over_budget_stops_run_with_budget() {
    let ref_arrived = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ref_release = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let arrived_srv = std::sync::Arc::clone(&ref_arrived);
    let release_srv = std::sync::Arc::clone(&ref_release);
    let (port, seen) = spawn_concurrent_mock_model_server(move |_body, index| {
        if index == 0 {
            arrived_srv.store(true, Ordering::SeqCst);
            while !release_srv.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(
                    r#"{"decision":"CONTINUE","plateau_score":10,"diagnosis":"draining spent"}"#,
                    100_000,
                    10_000,
                ),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(
                    r#"{"decision":"CONTINUE","plateau_score":10,"diagnosis":"unexpected extra"}"#,
                    100_000,
                    10_000,
                ),
            )
        }
    });

    let swarm = Swarm::new(&[r#"
printf '{"event":"tool","at":1000,"command":"true","exit":0}\n{"event":"tool","at":1001,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
idle
"#])
    .with("sandbox", json!("none"))
    .with("minutes", json!(5.0))
    .with("budget_dollars", json!(0.25))
    .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
    .with(
        "prices",
        json!({ "input": 2.0, "cached_input": 0.5, "output": 10.0 }),
    )
    .with(
        "referee",
        json!({ "kind": "plateau", "check_every_turns": 2 }),
    );

    let child = swarm.spawn();
    wait_for(
        "plateau referee call arrived and control socket ready",
        || ref_arrived.load(Ordering::SeqCst) && swarm.run.join("control.sock").exists(),
    );

    let mod_out = swarm
        .command("modify")
        .args(["1", "--message", "cancel in-flight referee"])
        .output()
        .expect("modify agent 1 to move referee to draining_referees");
    assert!(
        mod_out.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_out.stderr)
    );

    ref_release.store(true, Ordering::SeqCst);
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "budget");
    let checks = swarm.events_named("referee_check");
    assert_eq!(checks.len(), 1, "{checks:?}");
    assert_eq!(checks[0]["cancelled"], true);
    assert_eq!(seen.lock().expect("lock seen").len(), 1);
}

#[test]
fn continue_with_missing_or_tampered_session_dir_preserves_proxy_usage_and_enforces_budget() {
    let (port, _seen) = spawn_concurrent_mock_model_server(move |_body, _index| {
        (
            200,
            "text/event-stream",
            openai_sse_message_with_usage("done", 50_000, 0),
        )
    });

    let mut swarm = Swarm::new(&["exit 1"])
        .with("sandbox", json!("none"))
        .with("minutes", json!(0.1))
        .with("budget_dollars", json!(0.50))
        .with(
            "prices",
            json!({ "input": 10.0, "cached_input": 0.0, "output": 0.0 }),
        )
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
        .with("agents", json!(1));
    swarm.test_agent_program = None;

    swarm.ended("budget");
    let usage_path = swarm.run.join("proxy-usage/1.json");
    assert!(usage_path.is_file());
    let usage_before: Value =
        serde_json::from_str(&read(&usage_path)).expect("parse proxy-usage/1.json");
    assert_eq!(usage_before["input_tokens"], json!(50_000));

    std::fs::remove_dir_all(swarm.run.join("agents/1")).expect("remove agents/1 without replace");
    let budget_err = swarm.refuses("continue", &[]);
    assert!(
        budget_err.contains("raise budget_dollars"),
        "missing agents/1 without replace must still enforce proxy-usage budget_dollars: {budget_err}"
    );
    assert!(
        usage_path.is_file(),
        "failed continue must not delete live proxy-usage/1.json"
    );

    let swarm_raised = swarm.with("budget_dollars", json!(5.0));
    std::fs::write(swarm_raised.run.join("agents/1"), "not a directory")
        .expect("plant regular file at agents/1");
    let tamper_err = swarm_raised.refuses("continue", &[]);
    assert!(
        tamper_err.contains("is not a directory"),
        "tampered non-dir agents/1 with matching leg must be rejected: {tamper_err}"
    );
    assert!(
        usage_path.is_file(),
        "tampered agents/1 rejection must not delete live proxy-usage/1.json"
    );

    std::fs::remove_file(swarm_raised.run.join("agents/1")).expect("remove planted file");
    swarm_raised.continued("agents_finished");
    let usage_after: Value =
        serde_json::from_str(&read(&usage_path)).expect("parse proxy-usage/1.json after continue");
    assert!(
        usage_after["input_tokens"].as_u64().unwrap_or(0) >= 50_000,
        "continue must preserve prior proxy-usage tokens when session_matches_leg: {usage_after}"
    );
    let starts = swarm_raised.events_named("start");
    let part2_start = starts.last().expect("part 2 start event");
    assert_eq!(
        part2_start["agent_epochs"][0]["input_tokens"],
        json!(50_000),
        "part 2 start epoch must preserve prior proxy-usage tokens: {part2_start}"
    );
}

#[test]
fn flagless_replace_clears_referee_disabled_even_with_dedicated_referee_model() {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_srv = std::sync::Arc::clone(&calls);
    let (port, _seen) = spawn_concurrent_mock_model_server(move |_body, _index| {
        let n = calls_srv.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            (
                400,
                "application/json",
                json!({"error": {"message": "temporary fatal on leg 1"}}).to_string(),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(
                    r#"{"decision":"CONTINUE","plateau_score":10,"diagnosis":"healthy on leg 2"}"#,
                    100,
                    20,
                ),
            )
        }
    });

    let swarm = Swarm::new(&[r#"
printf '{"event":"tool","at":1000,"command":"true","exit":0}\n{"event":"tool","at":1001,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
idle
"#])
    .with("sandbox", json!("none"))
    .with("minutes", json!(5.0))
    .with(
        "referee_model",
        json!({
            "model": "dedicated-ref",
            "api_base": format!("http://127.0.0.1:{port}/v1"),
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
        }),
    )
    .with(
        "referee",
        json!({ "kind": "plateau", "check_every_turns": 2 }),
    );

    let child = swarm.spawn();
    wait_for("leg 1 hit fatal referee error", || {
        swarm.run.join("control.sock").exists()
            && swarm
                .events_named("referee_check")
                .iter()
                .any(|ev| ev["agent"] == 1 && ev["leg"] == 1 && ev["status"] == "fatal_error")
    });

    swarm.replace(1);
    wait_for("leg 2 referee ran after flagless replace", || {
        swarm
            .events_named("referee_check")
            .iter()
            .any(|ev| ev["agent"] == 1 && ev["leg"] == 2 && ev["status"] == "ok")
    });

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
}

#[test]
fn quiescing_fallback_slot_1_switches_referee_to_slot_2_and_clears_disabled() {
    let (port, _seen) = spawn_concurrent_mock_model_server(move |body, _index| {
        let model = body["model"].as_str().unwrap_or("");
        if model == "bad-slot1-model" {
            (
                400,
                "application/json",
                json!({"error": {"message": "unknown slot1 model"}}).to_string(),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_message_with_usage(
                    r#"{"decision":"CONTINUE","plateau_score":10,"diagnosis":"slot2 fallback ok"}"#,
                    100,
                    20,
                ),
            )
        }
    });

    let swarm = Swarm::new(&[
        r#"
printf '{"event":"tool","at":1000,"command":"true","exit":0}\n{"event":"tool","at":1001,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
idle
"#,
        r#"
printf '{"event":"tool","at":1000,"command":"true","exit":0}\n{"event":"tool","at":1001,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
await test -e "$ROOT/a2-second-burst"
printf '{"event":"tool","at":1002,"command":"true","exit":0}\n{"event":"tool","at":1003,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
idle
"#,
        "echo quota-q >&2; exit 3",
    ])
    .with("sandbox", json!("none"))
    .with("minutes", json!(5.0))
    .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
    .with(
        "referee",
        json!({ "kind": "plateau", "check_every_turns": 2 }),
    );
    swarm.add_account("acct-a", r#"{"api_key":"sk-a"}"#);
    swarm.add_account("acct-b", r#"{"api_key":"sk-b"}"#);
    swarm.add_account("acct-q", r#"{"api_key":"sk-q"}"#);
    let mut swarm = swarm.with(
        "agents",
        json!([
            { "name": "a1", "account": "acct-a", "model": "bad-slot1-model", "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 } },
            { "name": "a2", "account": "acct-b", "model": "good-slot2-model", "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 } },
            { "name": "a3", "account": "acct-q", "model": "good-slot2-model", "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 } }
        ]),
    );
    swarm
        .config
        .as_object_mut()
        .expect("config object")
        .remove("model");
    swarm
        .config
        .as_object_mut()
        .expect("config object")
        .remove("prices");

    let child = swarm.spawn();
    wait_for(
        "acct-q quiesced and slot 1 & 2 hit fatal referee errors",
        || {
            let checks = swarm.events_named("referee_check");
            swarm.run.join("control.sock").exists()
                && swarm
                    .events_named("agent_quiesced")
                    .iter()
                    .any(|ev| ev["agent"] == 3)
                && checks
                    .iter()
                    .any(|ev| ev["agent"] == 1 && ev["status"] == "fatal_error")
                && checks
                    .iter()
                    .any(|ev| ev["agent"] == 2 && ev["status"] == "fatal_error")
        },
    );

    let rep_out = swarm
        .command("replace")
        .args(["1", "--account", "acct-q"])
        .output()
        .expect("replace slot 1 onto quiesced acct-q");
    assert!(
        rep_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_out.stderr)
    );
    wait_for("slot 1 quiesced onto acct-q", || {
        swarm
            .events_named("agent_quiesced")
            .iter()
            .any(|ev| ev["agent"] == 1)
    });

    std::fs::write(swarm.root.join("a2-second-burst"), "").expect("trigger slot 2 second burst");
    wait_for(
        "slot 2 referee re-enabled after fallback switched from slot 1 to slot 2",
        || {
            swarm
                .events_named("referee_check")
                .iter()
                .any(|ev| ev["agent"] == 2 && ev["status"] == "ok")
        },
    );

    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
}
