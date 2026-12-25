use super::*;

#[test]
fn removed_config_keys_are_rejected_and_default_continue_notices_work() {
    for (key, value) in [
        ("continue_message", json!("Keep going.")),
        ("operating_principle", json!("/tmp/principle.md")),
        ("agent_prompt", json!("/tmp/prompt.md")),
        ("end_warning_minutes", json!(5.0)),
        ("auth_file", json!("/tmp/auth.json")),
        ("auth_base", json!("https://auth.openai.com")),
        ("roles", json!([])),
        ("bash_output_bytes_max", json!(4096)),
        ("model_call_seconds_max", json!(30)),
        ("retries", json!(1)),
        ("retry_wait_seconds", json!(1)),
        ("refusals_max", json!(1)),
    ] {
        let error = Swarm::new(&["exit 1"]).with(key, value).refused();
        assert!(error.contains("unknown field"), "key={key} error={error}");
    }

    let script = r#"
echo start >> starts
n=$(wc -l < starts)
if ls "$session"/inbox/*-continue.md >/dev/null 2>&1; then
  cat "$session"/inbox/*-continue.md > "continue-$n"
  rm "$session"/inbox/*-continue.md
fi
if ls "$session"/inbox/*-continues.md >/dev/null 2>&1; then
  cat "$session"/inbox/*-continues.md > "continues-$n"
  rm "$session"/inbox/*-continues.md
fi
case "$n" in
  1) exit 0 ;;
  2) exit 1 ;;
  3) exit 1 ;;
  4) exit 1 ;;
  *) exit 1 ;;
esac
"#;

    let swarm = Swarm::new(&[script]);
    let brief = swarm.brief("brief.md", b"First brief.\n");
    let swarm = swarm.with("minutes", json!(5.0)).with(
        "agents",
        json!([{ "name": "worker", "count": 1, "brief": &brief }]),
    );
    swarm.ended("agents_ended");

    assert_eq!(read(&swarm.work(1, "continue-2")), "Continue.\n");

    swarm.continued("agents_ended");
    assert_eq!(read(&swarm.work(1, "continues-3")), "The run continues.\n");

    std::fs::write(&brief, "Second brief.\n").expect("update brief");
    swarm.continued("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "continues-4")),
        "The run continues. Your task instructions in $SMENOS_SESSION/task.md changed; read $SMENOS_SESSION/task.md before your next step.\n"
    );

    let backoff_script = r#"
echo start >> starts
n=$(wc -l < starts)
if ls "$session"/inbox/*-continue.md >/dev/null 2>&1; then
  cat "$session"/inbox/*-continue.md > "continue-$n"
  rm "$session"/inbox/*-continue.md
fi
case "$n" in
  1) exit 0 ;;
  2) exit 1 ;;
  *) exit 1 ;;
esac
"#;
    let backoff_swarm = Swarm::new(&[backoff_script])
        .with_continue_wait(Some(1))
        .with("minutes", json!(5.0));
    backoff_swarm.ended("agents_ended");
    assert_eq!(
        read(&backoff_swarm.work(1, "continue-2")),
        "The run continues. Do not end your turn just to wait, poll, or reset context (ending a turn does not reset $SMENOS_SESSION/transcript.json); pick concrete work consistent with your role and work in work/.\n"
    );

    let wake_swarm = Swarm::new(&[r#"
echo start >> starts
n=$(wc -l < starts)
if ls "$session"/inbox/*-continue.md >/dev/null 2>&1; then
  cat "$session"/inbox/*-continue.md > "continue-$n"
  rm "$session"/inbox/*-continue.md
fi
case "$n" in
  1)
    echo "hold wake 1" > answer
    submit answer >/dev/null
    exit 0
    ;;
  2)
    touch "$ROOT/agent1_woken"
    exit 1
    ;;
  *) exit 1 ;;
esac
"#])
    .with_continue_wait(Some(60))
    .with("minutes", json!(5.0));

    let child = wake_swarm.spawn();
    wait_for("agent 1 enters backoff wait", || {
        wake_swarm.package.join("started-wake").exists()
            && wake_swarm
                .events_named("agent_exit")
                .iter()
                .any(|event| event["agent"] == 1 && event["exit"] == 0)
    });
    std::fs::write(wake_swarm.package.join("open-wake"), "").expect("release wake judge");
    wait_for("agent 1 woken by inbox", || {
        wake_swarm.root.join("agent1_woken").exists()
    });
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(wake_swarm.end()["reason"], "agents_ended");
    assert_eq!(
        read(&wake_swarm.work(1, "continue-2")),
        "The run continues.\n"
    );
}

#[test]
fn swarm_status_reports_pending_judge_queue_depth_until_drained() {
    let swarm = Swarm::new(&[r#"
echo 5 > answer
submit answer > sub1 || exit 2
await judged 1
echo 'hold a 10' > answer
submit answer > sub2 || exit 2
echo 'hold b 20' > answer
submit answer > sub3 || exit 2
touch "$ROOT/submitted-all"
await test -e "$ROOT/release-agent"
exit 1"#])
    .judge_concurrency(1);
    let child = swarm.spawn();
    wait_for("three submissions accepted with two pending", || {
        swarm.root.join("submitted-all").exists()
            && swarm.package.join("started-a").exists()
            && swarm.events_named("submission").len() == 3
            && swarm.events_named("result").len() == 1
    });
    let status_two_pending = swarm.status();
    assert!(
        status_two_pending.contains("\nsubmissions\t1 (2 pending)\n"),
        "{status_two_pending}"
    );
    assert!(
        status_two_pending.contains("\n1\t-\tmodel-under-test\trunning\t1\t$0.00\t1\t1\t5\t"),
        "{status_two_pending}"
    );

    std::fs::write(swarm.package.join("open-a"), "").expect("open gate a");
    wait_for("submission 2 settled and submission 3 judging", || {
        swarm.run.join("results/1/2.json").exists() && swarm.package.join("started-b").exists()
    });
    let status_one_pending = swarm.status();
    assert!(
        status_one_pending.contains("\nsubmissions\t2 (1 pending)\n"),
        "{status_one_pending}"
    );

    std::fs::write(swarm.root.join("release-agent"), "").expect("release agent");
    wait_for("agent exits while submission 3 is still draining", || {
        swarm.events_named("agent_exit").len() == 1
    });
    let status_draining = swarm.status();
    assert!(
        status_draining.starts_with("run\trunning\n"),
        "{status_draining}"
    );
    assert!(
        status_draining.contains("\nsubmissions\t2 (1 pending)\n"),
        "{status_draining}"
    );

    std::fs::write(swarm.package.join("open-b"), "").expect("open gate b");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    let status_final = swarm.status();
    assert!(
        status_final.contains("\nsubmissions\t3\n"),
        "{status_final}"
    );
    assert!(
        !status_final.contains("pending"),
        "settled run must omit pending suffix: {status_final}"
    );

    let limit_swarm = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'limit 7' > answer
  submit answer > sub1 || exit 2
  idle
fi
await judged 1
exit 1"#])
    .enable_judge_limit();
    std::fs::write(limit_swarm.package.join("judge-limit"), "limit hit\n")
        .expect("set judge limit");
    limit_swarm.ended("judge_usage_limit");
    let status_after_limit = limit_swarm.status();
    assert!(
        status_after_limit.contains("\nsubmissions\t0 (1 pending)\n"),
        "{status_after_limit}"
    );
    std::fs::remove_file(limit_swarm.package.join("judge-limit")).expect("clear judge limit");
    limit_swarm.continued("agents_ended");
    let status_after_continue = limit_swarm.status();
    assert!(
        status_after_continue.contains("\nsubmissions\t1\n"),
        "{status_after_continue}"
    );
    assert!(
        !status_after_continue.contains("pending"),
        "{status_after_continue}"
    );
}

#[test]
fn malformed_submission_events_in_journal_are_rejected_by_status_and_continue() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'limit 7' > answer
  submit answer > sub1 || exit 2
  idle
fi
await judged 1
exit 1"#])
    .enable_judge_limit();
    std::fs::write(swarm.package.join("judge-limit"), "limit\n").expect("set judge limit");
    swarm.ended("judge_usage_limit");

    let journal_path = swarm.run.join("journal.jsonl");
    let unjudged_journal = read(&journal_path);
    let duplicate_line = format!(
        "{}\n",
        json!({"event": "submission", "at": 1, "number": 1, "agent": 1})
    );
    std::fs::write(&journal_path, format!("{unjudged_journal}{duplicate_line}"))
        .expect("append duplicate unjudged submission");
    let status_dup_unjudged = swarm.refuses("status", &[]);
    assert!(
        status_dup_unjudged.contains("duplicate submission event for number 1"),
        "{status_dup_unjudged}"
    );
    let cont_dup_unjudged = swarm.refuses("continue", &[]);
    assert!(
        cont_dup_unjudged.contains("duplicate submission event for number 1"),
        "{cont_dup_unjudged}"
    );

    std::fs::write(&journal_path, &unjudged_journal).expect("restore journal");
    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear judge limit");
    swarm.continued("agents_ended");

    let settled_journal = read(&journal_path);
    std::fs::write(&journal_path, format!("{settled_journal}{duplicate_line}"))
        .expect("append duplicate settled submission");
    let status_dup_settled = swarm.refuses("status", &[]);
    assert!(
        status_dup_settled.contains("duplicate submission event for number 1"),
        "{status_dup_settled}"
    );
    let cont_dup_settled = swarm.refuses("continue", &[]);
    assert!(
        cont_dup_settled.contains("duplicate submission event for number 1"),
        "{cont_dup_settled}"
    );

    let zero_line = format!(
        "{}\n",
        json!({"event": "submission", "at": 1, "number": 0, "agent": 1})
    );
    std::fs::write(&journal_path, format!("{settled_journal}{zero_line}"))
        .expect("append zero submission");
    let status_zero = swarm.refuses("status", &[]);
    assert!(status_zero.contains("number 0"), "{status_zero}");
    let cont_zero = swarm.refuses("continue", &[]);
    assert!(cont_zero.contains("number 0"), "{cont_zero}");
}

#[test]
fn fresh_transcript_rejection_fails_fast_without_burning_restarts_and_recovers_on_continue() {
    let (port, seen) = spawn_mock_model_server(|body, _| {
        if body["model"].as_str() == Some("bad-model") {
            (
                400,
                "application/json",
                json!({ "error": { "message": "unknown model: bad-model" } }).to_string(),
            )
        } else {
            (200, "text/event-stream", openai_sse_message("Recovered."))
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
        .with_continue_wait(Some(60))
        .with("sandbox", json!("bwrap"))
        .with("model", json!("bad-model"))
        .with("minutes", json!(1.0));
    write_valid_openai_auth(&swarm);

    swarm.ended_failed("agents_ended");
    assert_eq!(seen.lock().expect("lock seen").len(), 1);
    assert_eq!(swarm.events_named("agent_start").len(), 1);
    let exits = swarm.events_named("agent_exit");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0]["exit"], 1);
    assert_eq!(exits[0]["then"], "rejected");
    assert!(exits[0].get("window_restarts").is_none());
    assert!(exits[0].get("wait_seconds").is_none());
    let output_line = exits[0]["output_last_line"]
        .as_str()
        .expect("output last line");
    assert!(
        output_line.contains("unknown model: bad-model"),
        "{output_line}"
    );

    let status = swarm.status();
    assert!(status.starts_with("run\tended: agents_ended\n"), "{status}");
    assert!(
        status.contains("1\t-\tbad-model\tended: rejected\t1\t$0.00\t0\t0\t-\t-\t"),
        "{status}"
    );
    assert!(status.contains("unknown model: bad-model"), "{status}");

    let swarm = swarm.with("model", json!("good-model"));
    swarm.continued("agents_finished");
    assert_eq!(seen.lock().expect("lock seen").len(), 2);
    assert_eq!(read(&swarm.run.join("agents/1/result.md")), "Recovered.");
    let continued_status = swarm.status();
    assert!(
        continued_status.starts_with("run\tended: agents_finished\n"),
        "{continued_status}"
    );
    assert!(
        continued_status.ends_with("1\t-\tgood-model\tfinished\t2\t$0.00\t0\t0\t-\t-\t-\n"),
        "{continued_status}"
    );
}

#[test]
fn fresh_transcript_rejection_isolates_failing_agent_and_handles_mid_run_restarted_rejection() {
    let (port, seen) = spawn_mock_model_server(|body, _| {
        if body["model"].as_str() == Some("bad-role-model") {
            (
                422,
                "application/json",
                json!({ "error": { "message": "policy rejected role prompt" } }).to_string(),
            )
        } else {
            (
                200,
                "text/event-stream",
                openai_sse_message("Agent 2 done."),
            )
        }
    });

    let swarm = configure_real_agent(Swarm::new(&["exit 1", "exit 1"]), port);
    write_valid_openai_auth(&swarm);
    let brief_a = swarm.brief("brief-a.md", b"Role A.\n");
    let brief_b = swarm.brief("brief-b.md", b"Role B.\n");
    let swarm = swarm
        .with_continue_wait(Some(60))
        .with("minutes", json!(1.0))
        .with(
            "agents",
            json!([
                { "name": "broken", "count": 1, "brief": brief_a, "model": "bad-role-model" },
                { "name": "healthy", "count": 1, "brief": brief_b, "model": "good-role-model" },
            ]),
        );

    swarm.ended("agents_finished");
    assert_eq!(seen.lock().expect("lock seen").len(), 2);
    assert_eq!(
        swarm
            .events_named("agent_start")
            .iter()
            .filter(|event| event["agent"] == 1)
            .count(),
        1
    );
    let agent1_exits: Vec<Value> = swarm
        .events_named("agent_exit")
        .into_iter()
        .filter(|event| event["agent"] == 1)
        .collect();
    assert_eq!(agent1_exits.len(), 1);
    assert_eq!(agent1_exits[0]["then"], "rejected");
    assert_eq!(read(&swarm.run.join("agents/2/result.md")), "Agent 2 done.");
    let status = swarm.status();
    assert!(
        status.contains("1\tbroken\tbad-role-model\tended: rejected\t1\t$0.00\t0\t0\t-\t-\t"),
        "{status}"
    );
    assert!(
        status.contains("2\thealthy\tgood-role-model\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{status}"
    );

    swarm.replace(1);
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "broken", "count": 1, "brief": brief_a, "model": "good-role-model" },
            { "name": "healthy", "count": 1, "brief": brief_b, "model": "good-role-model" },
        ]),
    );
    swarm.continued("agents_finished");
    assert_eq!(read(&swarm.run.join("agents/1/result.md")), "Agent 2 done.");

    let (mid_port, mid_seen) = spawn_mock_model_server(|_, index| match index {
        0 => (
            200,
            "text/event-stream",
            openai_sse_bash("c1", "echo hi > note.txt"),
        ),
        _ => (
            400,
            "application/json",
            json!({ "error": { "message": "persistent refusal" } }).to_string(),
        ),
    });
    let mid_swarm = configure_real_agent(Swarm::new(&["exit 1"]), mid_port)
        .with_continue_wait(Some(60))
        .with("minutes", json!(1.0));
    write_valid_openai_auth(&mid_swarm);

    mid_swarm.ended("agents_ended");
    let mid_requests = mid_seen.lock().expect("lock seen");
    assert_eq!(mid_requests.len(), 4);
    assert_eq!(
        mid_requests[2]["input"][2]["output"],
        "[agent] the model API rejected the request after this command; its output was omitted from the transcript. Files are untouched; inspect selectively or take a different step."
    );
    assert_eq!(mid_requests[3]["input"].as_array().expect("input").len(), 2);
    assert_eq!(
        mid_requests[3]["input"][1]["content"][0]["text"],
        "[agent] The transcript was started again from the task. Files are untouched."
    );
    drop(mid_requests);
    assert_eq!(mid_swarm.events_named("agent_start").len(), 1);
    let mid_exits = mid_swarm.events_named("agent_exit");
    assert_eq!(mid_exits.len(), 1);
    assert_eq!(mid_exits[0]["then"], "rejected");
    assert!(mid_exits[0].get("window_restarts").is_none());
}

#[test]
fn turn_one_transient_failure_still_restarts_and_stale_rejected_journal_does_not_leak() {
    let transient = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1|2)
    echo 'temporary upstream outage' >&2
    exit 1
    ;;
*)
    printf 'Recovered after 500.' > "$session/result.md"
    exit 0
    ;;
esac"#])
    .allow_restarts()
    .with("minutes", json!(1.0));

    transient.ended("agents_finished");
    assert_eq!(transient.events_named("agent_start").len(), 3);
    let transient_then: Vec<Value> = transient
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        transient_then,
        [
            json!([1, "restart"]),
            json!([1, "restart"]),
            json!([0, "finished"]),
        ]
    );
    assert_eq!(
        read(&transient.run.join("agents/1/result.md")),
        "Recovered after 500."
    );

    let stale = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    printf '{"event":"end","reason":"rejected","error":"bad task","at":1}\n' >> "$session/journal.jsonl"
    echo 'agent: the model API rejected the request: bad task' >&2
    exit 1
    ;;
2|3)
    echo 'transient crash without journal end' >&2
    exit 1
    ;;
*)
    exit 0
    ;;
esac"#])
    .allow_restarts()
    .with("minutes", json!(1.0));

    stale.ended_failed("agents_ended");
    assert_eq!(stale.events_named("agent_start").len(), 1);
    assert_eq!(stale.events_named("agent_exit")[0]["then"], "rejected");

    stale.continued("agents_finished");
    let part2_exits: Vec<Value> = stale
        .events_named("agent_exit")
        .into_iter()
        .skip(1)
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        part2_exits,
        [
            json!([1, "restart"]),
            json!([1, "restart"]),
            json!([0, "finished"]),
        ]
    );

    let spoofed = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    printf '{"event":"end","reason":"rejected","error":"fake","at":1}\n' >> "$session/journal.jsonl"
    printf '{"event":"tool","command":"true","exit":0,"killed":false,"seconds":0,"at":2}\n' >> "$session/journal.jsonl"
    exit 1
    ;;
2)
    printf '{"event":"end","reason":"rejected","error":"wrong code","at":3}\n' >> "$session/journal.jsonl"
    exit 5
    ;;
3)
    printf '{"event":"end","reason":"rejected","error":"partial","at":4}\n{"event":"model"' >> "$session/journal.jsonl"
    exit 1
    ;;
*)
    exit 0
    ;;
esac"#])
    .allow_restarts()
    .with("minutes", json!(1.0));

    spoofed.ended("agents_finished");
    let spoofed_exits: Vec<Value> = spoofed
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        spoofed_exits,
        [
            json!([1, "restart"]),
            json!([5, "restart"]),
            json!([1, "restart"]),
            json!([0, "finished"]),
        ]
    );

    let pre_read = Swarm::new(&[r#"
printf 'bad-line\n{"event":"end","reason":"rejected","error":"pre-read","at":1}\n' >> "$session/journal.jsonl"
await grep -q '"agent_journal_rejected"' "$SMENOS_RUN/journal.jsonl"
echo 'agent: the model API rejected the request: pre-read' >&2
exit 1"#])
    .allow_restarts()
    .with_continue_wait(Some(60));

    pre_read.ended_failed("agents_ended");
    assert_eq!(pre_read.events_named("agent_start").len(), 1);
    let pre_read_exits = pre_read.events_named("agent_exit");
    assert_eq!(pre_read_exits.len(), 1);
    assert_eq!(pre_read_exits[0]["then"], "rejected");
}

#[test]
fn fresh_transcript_rejection_adversarial_journal_guards() {
    let unterminated = Swarm::new(&[r#"
printf '{"event":"end","reason":"rejected","error":"stale-unterminated","at":1}' > "$session/journal.jsonl"
exit 1"#])
    .allow_restarts();

    unterminated.ended_failed("agents_ended");
    let part1_exits = unterminated.events_named("agent_exit");
    assert_eq!(part1_exits.len(), 4);
    assert!(part1_exits.iter().all(|event| event["then"] != "rejected"));
    assert_eq!(part1_exits[3]["then"], "ended");

    let state_dir = unterminated.run.join("agents/1/state");
    std::fs::create_dir_all(&state_dir).expect("create state dir");
    std::fs::write(
        state_dir.join("state.json"),
        r#"{"provider":"openai-responses"}"#,
    )
    .expect("write incomplete state");
    write_valid_openai_auth(&unterminated);
    let unterminated = configure_real_agent(unterminated, 1);
    unterminated.continued("agents_ended");
    let part2_exits: Vec<Value> = unterminated
        .events_named("agent_exit")
        .into_iter()
        .skip(part1_exits.len())
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        part2_exits,
        [
            json!([1, "restart"]),
            json!([1, "restart"]),
            json!([1, "restart"]),
            json!([1, "ended"]),
        ]
    );

    let unlinked = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
    printf 'bad-line\n{"event":"end","reason":"rejected","error":"unlinked","at":1}\n' >> "$session/journal.jsonl"
    await grep -q '"agent_journal_rejected"' "$SMENOS_RUN/journal.jsonl"
    rm -f "$session/journal.jsonl"
    exit 1
fi
exit 0"#])
    .allow_restarts()
    .with("minutes", json!(1.0));

    unlinked.ended("agents_finished");
    let unlinked_exits: Vec<Value> = unlinked
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        unlinked_exits,
        [json!([1, "restart"]), json!([0, "finished"])]
    );

    let truncated = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
    printf 'bad-line\n{"event":"end","reason":"rejected","error":"truncated","at":1}\n' >> "$session/journal.jsonl"
    await grep -q '"agent_journal_rejected"' "$SMENOS_RUN/journal.jsonl"
    : > "$session/journal.jsonl"
    exit 1
fi
exit 0"#])
    .allow_restarts()
    .with("minutes", json!(1.0));

    truncated.ended("agents_finished");
    let truncated_exits: Vec<Value> = truncated
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        truncated_exits,
        [json!([1, "restart"]), json!([0, "finished"])]
    );
}
