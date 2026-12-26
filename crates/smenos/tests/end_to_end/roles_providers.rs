use super::*;

#[test]
fn role_overrides_validation_refuses_invalid_values() {
    let base = Swarm::new(&["exit 1"]);
    let brief = base.brief("role.md", b"Focus on proofs.\n");
    for (key, value, expected) in [
        ("model", json!(""), "model is blank"),
        ("reasoning_effort", json!(""), "reasoning_effort is blank"),
        (
            "agents",
            json!([{ "name": "scout", "brief": brief, "model": "" }]),
            "the model of agent \"scout\" is blank",
        ),
        (
            "agents",
            json!([{ "name": "scout", "brief": brief, "reasoning_effort": "" }]),
            "the reasoning_effort of agent \"scout\" is blank",
        ),
        (
            "agents",
            json!([{
                "name": "scout",
                "brief": brief,
                "prices": { "input": -1.0, "cached_input": 0.5, "output": 2.0 },
            }]),
            "prices.input of agent \"scout\" is -1; give dollars per million tokens, zero or more",
        ),
        (
            "agents",
            json!([{
                "name": "scout",
                "brief": brief,
                "prices": { "input": 1.0, "cached_input": -0.25, "output": 2.0 },
            }]),
            "prices.cached_input of agent \"scout\" is -0.25; give dollars per million tokens, zero or more",
        ),
        (
            "agents",
            json!([{
                "name": "scout",
                "brief": brief,
                "prices": { "input": 1.0, "cached_input": 0.5, "output": -3.0 },
            }]),
            "prices.output of agent \"scout\" is -3; give dollars per million tokens, zero or more",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).with(key, value);
        let error = swarm.refused();
        assert!(error.contains(expected), "{key}: {error}");
        assert!(!swarm.run.join("journal.jsonl").exists());
    }
}

#[test]
fn swarm_status_last_move_tracks_active_time_and_excludes_crash_gap_and_agent_replaced() {
    let frontier_run = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    exit 1
    ;;
2)
    printf '%s\n' '{"status":"valid","score":{"work":50,"gap":5},"feedback":"first"}' > answer
    submit answer > /dev/null
    await judged 1
    exit 1
    ;;
3)
    printf '%s\n' '{"status":"valid","score":{"work":40,"gap":6},"feedback":"second"}' > answer
    submit answer > /dev/null
    await judged 2
    exit 1
    ;;
esac"#])
    .judge_metrics(json!({ "work": "lower", "gap": "higher" }));

    frontier_run.ended_failed("agents_ended");
    let nl_status_1 = frontier_run.status();
    assert!(
        nl_status_1.contains("\nfrontier\tnone\nlast_move\tnone\n"),
        "{nl_status_1}"
    );

    frontier_run.continued("agents_ended");
    let mut nl_lines = Vec::new();
    let mut start_seen = 0_u64;
    for mut event in frontier_run.events() {
        let name = event["event"].as_str().expect("event name").to_owned();
        if name == "start" {
            start_seen += 1;
        }
        let ts = match (start_seen, name.as_str()) {
            (1, "start") => 1_000_u64,
            (1, "end") => 1_300_u64,
            (1, _) => 1_100_u64,
            (2, "start") => 10_000_u64,
            (2, "frontier") => 10_120_u64,
            (2, "end") => 10_600_u64,
            (2, _) => 10_120_u64,
            _ => 10_600_u64,
        };
        event["at"] = json!(ts);
        nl_lines.push(event.to_string());
    }
    std::fs::write(
        frontier_run.run.join("journal.jsonl"),
        format!("{}\n", nl_lines.join("\n")),
    )
    .expect("rewrite frontier journal");

    let nl_status_2 = frontier_run.status();
    assert!(
        nl_status_2.contains("\nlast_move\t8m ago\n"),
        "active age after frontier move at 10120 until end at 10600 is 8m: {nl_status_2}"
    );

    frontier_run.continued("agents_ended");
    let nl_status_3 = frontier_run.status();
    assert!(
        nl_status_3.contains("\nlast_move\t0m ago\n"),
        "new frontier movement in part 3 resets last_move to 0m ago: {nl_status_3}"
    );

    let swarm = Swarm::new(&["exit 1"]).starting_record("10\n");

    swarm.ended_failed("agents_ended");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs();
    let part1_start = now - 7_200;
    let part1_record = part1_start + 60;
    let part1_last_active = part1_start + 120;
    let offline_replace = part1_start + 3_600;

    let mut crashed_journal = Vec::new();
    for mut event in swarm.events() {
        let name = event["event"].as_str().expect("event name").to_owned();
        if name == "end" {
            continue;
        }
        let ts = match name.as_str() {
            "start" => part1_start,
            "result" | "record" => part1_record,
            _ => part1_last_active,
        };
        event["at"] = json!(ts);
        crashed_journal.push(event.to_string());
    }
    crashed_journal.push(format!(
        r#"{{"event":"agent_replaced","at":{offline_replace},"agent":1,"leg":2,"name":null,"model":"model-under-test","prices":{{"input":1.0,"cached_input":0.5,"output":2.0}},"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"dollars":0.0,"trace_offset":0}}"#
    ));
    std::fs::write(
        swarm.run.join("journal.jsonl"),
        format!("{}\n", crashed_journal.join("\n")),
    )
    .expect("write crashed journal");

    swarm.continued("agents_ended");

    let ends = swarm.events_named("end");
    assert_eq!(ends.len(), 2, "{ends:?}");
    assert_eq!(ends[0]["reason"], "interrupted", "{}", ends[0]);
    assert_eq!(
        ends[0]["at"].as_u64(),
        Some(part1_last_active),
        "synthetic end must close crashed part at last_event_at, not continue wall time: {}",
        ends[0]
    );

    let swarm_status = swarm.status();
    assert!(
        swarm_status.contains("\nlast_move\t1m ago\n"),
        "swarm status last_move must exclude 2h crash gap: {swarm_status}"
    );
}

#[test]
fn continue_refuses_changing_a_kept_agents_provider_until_replaced() {
    let swarm = Swarm::new(&["exit 1"]);
    swarm.add_account(
        "anthropic",
        r#"{"provider":"anthropic","api_key":"sk-ant-api03-secret"}"#,
    );

    swarm.ended_failed("agents_ended");

    let swarm = swarm
        .with("provider", json!("anthropic"))
        .with("api_base", json!("https://api.anthropic.com/v1"))
        .with("max_output_tokens", json!(16384));

    assert!(
        swarm
            .refuses("continue", &[])
            .contains("agent 1 ran with provider \"openai-responses\" and is now \"anthropic\"")
    );

    std::fs::create_dir_all(swarm.run.join("agents/1/state")).expect("create state dir");
    std::fs::write(
        swarm.run.join("agents/1/state/state.json"),
        r#"{"provider":"openai-responses"}"#,
    )
    .expect("write state");
    std::fs::remove_file(swarm.run.join("agents/1/config.json")).expect("remove agent config");
    assert!(
        swarm
            .refuses("continue", &[])
            .contains("agent 1 ran with provider \"openai-responses\" and is now \"anthropic\"")
    );

    swarm.replace(1);
    swarm.continued("agents_ended");

    let cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/config.json"))).expect("cfg");
    assert_eq!(cfg["provider"], "anthropic");
    assert_eq!(cfg["max_output_tokens"], 16384);
}

#[test]
fn rapid_exit_zero_backs_off_exponentially_and_wakes_immediately_on_inbox() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
count=$(wc -l < starts)
if [ "$count" -le 4 ]; then printf '{"event":"tool","command":"noop"}\n' >> "$session/journal.jsonl"; fi
case "$count" in
1)
    exit 0
    ;;
2)
    cat "$session"/inbox/*-continue.md > continue_2
    rm -f "$session"/inbox/*.md
    exit 0
    ;;
3)
    cat "$session"/inbox/*-continue.md > continue_3
    rm -f "$session"/inbox/*.md
    echo "hold wake 1" > answer
    submit answer > /dev/null
    exit 0
    ;;
4)
    cat "$session"/inbox/*-continue.md > continue_4
    ls "$session"/inbox > inbox_4
    rm -f "$session"/inbox/*.md
    touch "$ROOT/agent1_woken"
    exit 0
    ;;
*)
    exit 1
    ;;
esac
"#])
    .with("minutes", json!(5.0))
    .with_continue_wait(Some(1));

    let child = swarm.spawn();
    wait_for("agent 1 third backoff exit", || {
        swarm.package.join("started-wake").exists()
            && swarm
                .events_named("agent_exit")
                .iter()
                .filter(|event| event["agent"] == 1 && event["exit"] == 0)
                .count()
                >= 3
    });
    let before_wake = Instant::now();
    std::fs::write(swarm.package.join("open-wake"), "").expect("release wake judge");
    wait_for("agent 1 woken by inbox", || {
        swarm.root.join("agent1_woken").exists()
    });
    let wake_elapsed = before_wake.elapsed();
    assert!(
        wake_elapsed < Duration::from_secs(3),
        "expected immediate inbox wake well before 4s backoff, took {wake_elapsed:?}"
    );

    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");

    let agent1_exits: Vec<Value> = swarm
        .events_named("agent_exit")
        .into_iter()
        .filter(|event| event["agent"] == 1)
        .collect();
    assert_eq!(agent1_exits.len(), 5, "{agent1_exits:?}");
    assert_eq!(agent1_exits[0]["then"], "continue");
    assert_eq!(agent1_exits[0]["wait_seconds"], 1);
    assert_eq!(agent1_exits[1]["then"], "continue");
    assert_eq!(agent1_exits[1]["wait_seconds"], 2);
    assert_eq!(agent1_exits[2]["then"], "continue");
    assert_eq!(agent1_exits[2]["wait_seconds"], 4);
    assert_eq!(agent1_exits[3]["then"], "continue");
    assert_eq!(agent1_exits[3]["wait_seconds"], 1);
    assert_eq!(agent1_exits[4]["then"], "ended");

    let expected_backoff_msg = "The run continues. Do not end your turn just to wait, poll, or reset context (ending a turn does not reset $SMENOS_SESSION/transcript.json); pick concrete work consistent with your role and work in work/.\n";
    assert_eq!(read(&swarm.work(1, "continue_2")), expected_backoff_msg);
    assert_eq!(read(&swarm.work(1, "continue_3")), expected_backoff_msg);
    assert_eq!(read(&swarm.work(1, "continue_4")), "The run continues.\n");

    let finish_while_waiting = Swarm::new(&["echo start >> starts\nexit 0"])
        .with("minutes", json!(2.005))
        .with_continue_wait(None);
    finish_while_waiting.ended("agents_finished");
    assert_eq!(
        finish_while_waiting.events_named("agent_start").len(),
        1,
        "agent must transition to finished instead of respawning after continue_minutes_min"
    );
    let default_exits = finish_while_waiting.events_named("agent_exit");
    assert_eq!(default_exits.len(), 1, "{default_exits:?}");
    assert_eq!(default_exits[0]["then"], "continue");
    assert_eq!(default_exits[0]["wait_seconds"], 10);
    let finished_events = finish_while_waiting.events_named("agent_finished");
    assert_eq!(finished_events.len(), 1, "{finished_events:?}");
    assert_eq!(finished_events[0]["agent"], 1);
    let finish_status = finish_while_waiting.status();
    assert!(
        finish_status.ends_with("1\t-\tmodel-under-test\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{finish_status}"
    );
}

#[test]
fn status_reports_agent_idle_and_stall_visibility() {
    let stalled = Swarm::new(&["exit 1", "exit 1", "exit 1"]);
    stalled.ended_failed("agents_ended");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs();
    let stalled_epochs = json!([
        {
            "agent": 1,
            "model": "model-under-test",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        },
        {
            "agent": 2,
            "model": "model-under-test",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        },
        {
            "agent": 3,
            "model": "model-under-test",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        },
    ]);
    let journal = [
        json!({
            "event": "start",
            "at": now - 2000,
            "ends_at": now + 600,
            "agents": 3,
            "sandbox": "none",
            "agent_epochs": stalled_epochs,
        }),
        json!({ "event": "agent_start", "at": now - 2000, "agent": 1, "start": 1 }),
        json!({ "event": "agent_start", "at": now - 2000, "agent": 2, "start": 1 }),
        json!({ "event": "agent_start", "at": now - 1320, "agent": 3, "start": 1 }),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(stalled.run.join("journal.jsonl"), format!("{journal}\n"))
        .expect("write journal");
    std::fs::write(
        stalled.run.join("agents/1/journal.jsonl"),
        format!(
            "{}\n",
            json!({ "event": "tool", "at": now - 1500, "command": "sleep", "exit": 0 })
        ),
    )
    .expect("write agent 1 journal");
    std::fs::write(
        stalled.run.join("agents/2/journal.jsonl"),
        format!(
            "{}\n",
            json!({ "event": "model", "at": now - 120, "input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0 })
        ),
    )
    .expect("write agent 2 journal");
    let _ = std::fs::remove_file(stalled.run.join("agents/3/journal.jsonl"));

    let _stalled_lock = std::fs::File::open(&stalled.run).expect("open stalled run");
    _stalled_lock
        .try_lock()
        .expect("lock stalled run as live supervisor");
    let stalled_status = stalled.status();
    assert!(
        stalled_status.ends_with(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\t-\tmodel-under-test\trunning\t1\t$0.00\t0\t0\t-\t25m (stalled)\t-\n\
             2\t-\tmodel-under-test\trunning\t1\t$0.00\t0\t0\t-\t2m\t-\n\
             3\t-\tmodel-under-test\trunning\t1\t$0.00\t0\t0\t-\t22m (stalled)\t-\n"
        ),
        "{stalled_status}"
    );

    let continued_journal = format!(
        "{journal}\n{}\n{}\n{}\n",
        json!({ "event": "end", "at": now - 200, "reason": "interrupted", "spend_dollars": 0.0 }),
        json!({
            "event": "start",
            "at": now - 10,
            "ends_at": now + 600,
            "agents": 3,
            "sandbox": "none",
            "agent_epochs": stalled_epochs,
        }),
        json!({ "event": "agent_start", "at": now - 10, "agent": 1, "start": 2 }),
    );
    std::fs::write(stalled.run.join("journal.jsonl"), continued_journal)
        .expect("write continued journal");

    let continued_status = stalled.status();
    drop(_stalled_lock);
    assert!(
        continued_status.contains("\n1\t-\tmodel-under-test\trunning\t2\t$0.00\t0\t0\t-\t0m\t-\n"),
        "continued agent with fresh agent_start must not falsely stall on prior part journal: {continued_status}"
    );
    assert!(
        continued_status.contains("\n2\t-\tmodel-under-test\trunning\t1\t$0.00\t0\t0\t-\t0m\t-\n"),
        "continued agent before agent_start must floor idle at part start rather than leaking prior part journal: {continued_status}"
    );
}
