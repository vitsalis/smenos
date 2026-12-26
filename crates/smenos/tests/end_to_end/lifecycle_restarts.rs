use super::*;

#[test]
fn an_agent_that_replies_is_continued_on_the_same_session() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
[ "$(wc -l < starts)" -eq 1 ] && exit 0
cat "$session"/inbox/*-continue.md > continued
exit 1"#])
    .with("minutes", json!(5.0));
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "continued")), "Continue.\n");
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    let then: Vec<Value> = swarm
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(then, [json!([0, "continue"]), json!([1, "ended"])]);
    let exits = swarm.events_named("agent_exit");
    assert!(exits[0].get("output_last_line").is_none());
    assert_eq!(exits[1].get("output_last_line"), Some(&Value::Null));
    assert_eq!(swarm.events_named("agent_start").len(), 2);
}

#[test]
fn a_reply_inside_the_bound_is_not_continued_and_the_agent_stays_finished() {
    let swarm = Swarm::new(&[
        "echo start >> starts; echo 'Final report.'; exit 0",
        "touch $ROOT/two-started; idle",
    ]);
    let mut child = swarm.spawn();
    wait_for("the reply of agent 1", || !exits(&swarm).is_empty());
    wait_for("agent 2", || swarm.root.join("two-started").exists());
    let exit = &swarm.events_named("agent_exit")[0];
    assert_eq!(exit["then"], "finished");
    assert!(exit.get("output_last_line").is_none());
    let status = swarm.status();
    assert!(status.starts_with("run\trunning\n"), "{status}");
    assert!(
        status.ends_with(
            "1\t-\tmodel-under-test\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n\
             2\t-\tmodel-under-test\trunning\t1\t$0.00\t0\t0\t-\t0m\t-\n"
        ),
        "{status}"
    );
    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");
    assert_eq!(exits(&swarm), [json!([1, 0, "finished"])]);
    assert_eq!(swarm.events_named("agent_start").len(), 2);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    assert_eq!(inbox_names(&swarm, 1), Vec::<String>::new());
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.contains(&format!(
            "{END_FACT}- A reply without a tool call ends your work: no message tells you to continue.\n- Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it.\n- The current record metadata (record.json), rejection log (rejected.json), and winning files are read-only in"
        )),
        "{task}"
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\t-\tmodel-under-test\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n\
             2\t-\tmodel-under-test\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{status}"
    );
}

#[test]
fn an_agent_that_fails_is_restarted_up_to_the_bound() {
    let swarm = Swarm::new(&["echo start >> starts; exit 5"]).allow_restarts();
    swarm.ended_failed("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "starts")),
        "start\nstart\nstart\nstart\n"
    );
    let then: Vec<Value> = swarm
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"]]))
        .collect();
    assert_eq!(
        then,
        [
            json!([5, "restart"]),
            json!([5, "restart"]),
            json!([5, "restart"]),
            json!([5, "ended"])
        ]
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\t-\tmodel-under-test\tended: exit 5 after 3 restarts\t4\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );
}

#[test]
fn an_agent_that_fails_leaves_its_last_line_in_the_journal_and_the_status() {
    let swarm = Swarm::new(&[r#"
echo earlier
printf 'agent: the\tconfiguration is "wrong"\n\n  \n' >&2
exit 1"#]);
    swarm.ended_failed("agents_ended");
    let exits = swarm.events_named("agent_exit");
    assert_eq!(exits.len(), 1);
    assert_eq!(
        exits[0]["output_last_line"],
        "agent: the\tconfiguration is \"wrong\""
    );
    assert!(swarm.end().get("output_last_line").is_none());
    let status = swarm.status();
    assert!(status.starts_with("run\tended: agents_ended\n"), "{status}");
    assert!(
        status.ends_with(
            "1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\t\"agent: the\\tconfiguration is \\\"wrong\\\"\"\n"
        ),
        "{status}"
    );
}

#[test]
fn a_restarted_agents_exit_carries_the_line_of_the_start_that_failed() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1) echo first >&2;;
4) printf fourth >&2;;
esac
exit 1"#])
    .allow_restarts();
    swarm.ended_failed("agents_ended");
    let lines: Vec<Value> = swarm
        .events_named("agent_exit")
        .iter()
        .map(|event| event["output_last_line"].clone())
        .collect();
    assert_eq!(
        lines,
        [json!("first"), Value::Null, Value::Null, json!("fourth")]
    );
    assert_eq!(read(&swarm.run.join("agents/1/output")), "first\nfourth");
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\t-\tmodel-under-test\tended: exit 1 after 3 restarts\t4\t$0.00\t0\t0\t-\t-\t\"fourth\"\n"
        ),
        "{status}"
    );
}

#[test]
fn a_usage_limit_stops_the_whole_run() {
    let swarm = Swarm::new(&[
        "await test -e $ROOT/two-started; exit 3",
        "touch $ROOT/two-started; idle",
    ]);
    swarm.ended("usage_limit");
    assert_eq!(swarm.events_named("agent_start").len(), 2);
    let status = swarm.status();
    assert!(
        status.starts_with("run\tended: usage_limit\tnone\n"),
        "{status}"
    );
    assert!(
        status.ends_with(
            "1\t-\tmodel-under-test\tended: usage limit\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             2\t-\tmodel-under-test\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{status}"
    );
    let end = swarm.end();
    assert_eq!(end["agent"], 1);
    assert_eq!(end["output_last_line"], Value::Null);
}

#[test]
fn a_usage_limit_ends_the_run_with_what_the_agent_said() {
    let swarm = Swarm::new(&[
        "idle",
        r#"echo 'agent: the limit is reached: "try again later"' >&2; exit 3"#,
    ]);
    swarm.ended("usage_limit");
    let line = "agent: the limit is reached: \"try again later\"";
    let exits = swarm.events_named("agent_exit");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0]["then"], "usage_limit");
    assert_eq!(exits[0]["output_last_line"], line);
    let end = swarm.end();
    assert_eq!(end["agent"], 2);
    assert_eq!(end["output_last_line"], line);
    let status = swarm.status();
    assert!(
        status.starts_with(&format!("run\tended: usage_limit\t{}\n", json!(line))),
        "{status}"
    );
    assert!(
        status.ends_with(&format!(
            "1\t-\tmodel-under-test\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n\
             2\t-\tmodel-under-test\tended: usage limit\t1\t$0.00\t0\t0\t-\t-\t{}\n",
            json!(line)
        )),
        "{status}"
    );
}

#[test]
fn the_budget_stops_the_run() {
    let swarm = Swarm::new(&[r#"
echo 'not an event' >> "$session/journal.jsonl"
echo '{"event":"tool","command":"ls"}' >> "$session/journal.jsonl"
echo '{"event":"model","input_tokens":400000,"cached_input_tokens":200000,"output_tokens":100000}' >> "$session/journal.jsonl"
touch $ROOT/half
await test -e $ROOT/half-seen
echo '{"event":"model","input_tokens":400000,"cached_input_tokens":200000,"output_tokens":100000}' >> "$session/journal.jsonl"
idle"#])
    .with("context_window_tokens", json!(10_000_000))
    .with("budget_dollars", json!(1.0));
    let child = swarm.spawn();
    wait_for("the first spend", || swarm.root.join("half").exists());
    wait_for("the spend in status", || {
        swarm.status().contains("\nspend\t$0.50 / $1.00\n")
    });
    assert!(swarm.status().starts_with("run\trunning\n"));
    std::fs::write(swarm.root.join("half-seen"), "").expect("release the agent");
    let output = finished(child);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: budget\n"
    );
    assert_eq!(swarm.end()["spend_dollars"], 1.0);
    let rejected = swarm.events_named("agent_journal_rejected");
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["agent"], 1);
    let rej_err = rejected[0]["error"].as_str().expect("an error");
    assert!(
        rej_err.contains("line at byte 0 (12 bytes)") && !rej_err.contains("not an event"),
        "{rej_err}"
    );
    assert!(swarm.status().contains("\nspend\t$1.00 / $1.00\n"));
}

#[test]
fn an_interrupt_or_a_termination_stops_the_run_after_judging_what_was_submitted() {
    let swarm = Swarm::new(&["echo gate > answer; submit answer > number; idle"]);
    let mut child = swarm.spawn();
    wait_for("the submission", || {
        swarm.work(1, "number").exists() && read(&swarm.work(1, "number")) == "1\n"
    });
    signal(&child, "INT");
    assert!(exited(&mut child).signal().is_some());
    std::fs::write(swarm.package.join("open"), "").expect("open the gate");
    swarm.wait_end("interrupted");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 1.0));
    assert_eq!(read(&swarm.run.join("record/answer")), "gate\n");
}

#[test]
fn a_second_supervisor_and_a_second_run_are_refused() {
    let swarm = Swarm::new(&["touch started; idle"]);
    let child = swarm.spawn();
    wait_for("the agent", || swarm.work(1, "started").exists());
    let error = swarm.refused();
    assert!(error.contains("a supervisor is already running"), "{error}");
    assert!(swarm.events_named("end").is_empty());
    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
    let already_ran = swarm.refused();
    assert!(
        already_ran.contains(
            "already ran; continue it with `smenos continue`, or start a new run in a new directory",
        ),
        "{already_ran}"
    );
    assert_eq!(swarm.events_named("start").len(), 1);
}

#[test]
fn under_bwrap_an_agent_is_confined_and_what_it_started_ends_with_the_run() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer; submit answer; await judged 1
echo where > answer; submit answer; await judged 2
ls /package > package
cat /package/info.txt > problem
grep 'problem package' "$session/task.md" > fact
for target in "$SMENOS_RUN/results/1/9.json" "$SMENOS_RUN/results/forged" "$SMENOS_RUN/record/answer" "$SMENOS_RUN/record/record.json" "$SMENOS_RUN/shared/note" "$SMENOS_RUN/agents/2/work/forged" "$ROOT/forged" "$SMENOS_RUN/forged" /forged /home/forged /dev/forged /run/forged; do
  (echo forged > "$target") 2>/dev/null && echo "$target" >> written
done
(mkdir -p "$ROOT/elsewhere/work") 2>/dev/null && echo "$ROOT/elsewhere/work" >> written
(echo forged > "$ROOT/forged") 2> outside
echo forged >> "$SMENOS_RUN/journal.jsonl"
grep 'Commands start in' "$session/task.md" > start
pwd > where
echo kept > "$session/home/kept"
echo shared > /dev/shm/segment
cat /dev/shm/segment > segment
ls "$SMENOS_RUN/agents" > agents
cat "$ROOT/secret" > secret 2>/dev/null
cat "$SMENOS_RUN/record/answer" > record
echo scratch > /tmp/scratch
results > listing
mkfifo fifo
setsid sh -c 'exec 3> fifo; touch detached; sleep 100000' &
await test -e detached
touch done
idle"#,
        r#"
await test -e "$SMENOS_RUN/record/record.json"
cat "$SMENOS_RUN/record/answer" > seen_record
ls /tmp > tmp
touch done
idle"#,
    ])
    .with("sandbox", json!("bwrap"));
    std::fs::write(swarm.root.join("secret"), "secret\n").expect("write a secret");
    std::fs::write(swarm.package.join("public/info.txt"), PROBLEM).expect("write public info");
    let child = swarm.spawn();
    wait_for("the fifo", || swarm.work(1, "fifo").exists());
    let fifo = swarm.work(1, "fifo");
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = std::fs::File::open(fifo).and_then(|mut file| file.read_to_end(&mut bytes));
        let _ = sender.send(read.is_ok());
    });
    wait_for("both agents", || {
        swarm.work(1, "done").exists() && swarm.work(2, "done").exists()
    });
    assert!(
        receiver.try_recv().is_err(),
        "the detached process holds the fifo"
    );
    assert!(
        !swarm.work(1, "written").exists(),
        "{}",
        read(&swarm.work(1, "written"))
    );
    assert!(
        read(&swarm.work(1, "outside")).contains("Read-only file system"),
        "{}",
        read(&swarm.work(1, "outside"))
    );
    assert_eq!(
        read(&swarm.work(1, "start")),
        format!(
            "- Commands start in {}. Keep your files there or in /tmp.\n",
            swarm.run.join("agents/1/work").display()
        )
    );
    assert_eq!(
        read(&swarm.work(1, "where")),
        format!("{}\n", swarm.run.join("agents/1/work").display())
    );
    assert_eq!(read(&swarm.run.join("agents/1/home/kept")), "kept\n");
    assert_eq!(read(&swarm.work(1, "segment")), "shared\n");
    assert_eq!(read(&swarm.work(1, "agents")), "1\n");
    assert_eq!(read(&swarm.work(1, "package")), "info.txt\n");
    assert_eq!(
        read(&swarm.work(1, "fact")),
        "- The problem package is in /package.\n"
    );
    assert_eq!(read(&swarm.work(1, "problem")), PROBLEM);
    assert_eq!(
        swarm.result("1", 2)["feedback"],
        format!("from {}", swarm.package.display())
    );
    assert_eq!(read(&swarm.work(1, "secret")), "");
    assert_eq!(read(&swarm.work(1, "record")), "5\n");
    assert_eq!(
        read(&swarm.work(1, "listing")),
        format!(
            "number\tverdict\tmeasure\trecord\tfeedback\n\
             2\tinvalid\t-\t-\t\"from {}\"\n\
             1\tvalid\t5\trecord\t\"ok\"\n",
            swarm.package.display()
        )
    );
    assert_eq!(read(&swarm.work(2, "seen_record")), "5\n");
    assert_eq!(read(&swarm.work(2, "tmp")), "");
    assert_eq!(read(&swarm.run.join("record/answer")), "5\n");
    assert!(!swarm.root.join("forged").exists());
    assert!(!swarm.run.join("results/forged").exists());
    assert!(!swarm.run.join("agents/2/work/forged").exists());
    assert_eq!(read(&swarm.run.join("agent-tmp/1/scratch")), "scratch\n");
    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
    wait_for("the end of the detached process", || {
        receiver.try_recv() == Ok(true)
    });
    let task = read(&swarm.run.join("agents/2/task.md"));
    assert!(task.contains("/baton ($SMENOS_BATON)"), "{task}");
    assert!(
        task.contains("A job you leave running in the background"),
        "{task}"
    );
}

#[test]
fn standard_output_is_appended_to_the_trace_and_standard_error_to_the_output() {
    let swarm = Swarm::new(&[
        r#"
echo start >> starts
start=$(wc -l < starts)
echo "{\"start\":$start}"
echo "said $start" >&2
[ "$start" -eq 1 ] && exit 0
exit 1"#,
        r#"
head -c 1000000 /dev/zero | tr '\0' a
echo
echo second >&2
exit 1"#,
    ])
    .allow_restarts()
    .with("minutes", json!(5.0));
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.run.join("traces/1.jsonl")),
        "{\"start\":1}\n{\"start\":2}\n{\"start\":3}\n{\"start\":4}\n{\"start\":5}\n"
    );
    assert_eq!(
        read(&swarm.run.join("agents/1/output")),
        "said 1\nsaid 2\nsaid 3\nsaid 4\nsaid 5\n"
    );
    let line = format!("{}\n", "a".repeat(1_000_000));
    assert_eq!(read(&swarm.run.join("traces/2.jsonl")), line.repeat(4));
    assert_eq!(
        read(&swarm.run.join("agents/2/output")),
        "second\nsecond\nsecond\nsecond\n"
    );
    let lines: Vec<Value> = swarm
        .events_named("agent_exit")
        .iter()
        .filter(|event| event["agent"] == 1)
        .map(|event| event["output_last_line"].clone())
        .collect();
    assert_eq!(
        lines,
        [
            Value::Null,
            json!("said 2"),
            json!("said 3"),
            json!("said 4"),
            json!("said 5")
        ]
    );
}

#[test]
fn a_trace_left_without_a_line_end_gets_one_before_the_next_start() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
[ "$(wc -l < starts)" -eq 1 ] && { printf '{"half'; exit 0; }
echo '{"whole":true}'
exit 1"#])
    .with("minutes", json!(5.0));
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.run.join("traces/1.jsonl")),
        "{\"half\n{\"whole\":true}\n"
    );
}

#[test]
fn continue_session_probe_rejects_non_regular_or_non_object_session_files() {
    let swarm = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    swarm.ended_failed("agents_ended");
    let native_cfg_path = swarm.run.join("agents/1/config.json");
    let saved_cfg = read(&native_cfg_path);

    for bad_json in ["[]", "null"] {
        std::fs::write(&native_cfg_path, bad_json).expect("write non-object native config");
        let err = swarm.refuses("continue", &[]);
        assert!(
            err.contains("not a JSON object"),
            "expected non-object native config {bad_json} refusal, got: {err}"
        );
    }
    std::fs::write(&native_cfg_path, &saved_cfg).expect("restore native config");

    let state_dir = swarm.run.join("agents/1/state");
    std::os::unix::fs::symlink(swarm.root.join("missing-state-dir"), &state_dir)
        .expect("symlink state dir");
    let err = swarm.refuses("continue", &[]);
    assert!(err.contains("is a symlink"), "{err}");
    std::fs::remove_file(&state_dir).expect("remove symlink state dir");

    std::fs::create_dir_all(state_dir.join("state.json")).expect("directory at state.json");
    let err = swarm.refuses("continue", &[]);
    assert!(err.contains("is a directory"), "{err}");
    std::fs::remove_dir(state_dir.join("state.json")).expect("remove dir at state.json");
}

#[test]
fn restart_window_rapid_crash_loop_applies_backoff() {
    let rapid = Swarm::new(&[r#"
echo start >> starts
n=$(wc -l < starts)
if [ "$n" -eq 2 ]; then
    touch "$ROOT/start2-ready"
    await test -e "$ROOT/release-2"
fi
exit 5"#])
    .allow_restarts()
    .with_continue_wait(Some(1));

    let child = rapid.spawn();
    wait_for("start 2 ready", || {
        rapid.root.join("start2-ready").exists()
            && rapid
                .events_named("agent_start")
                .iter()
                .any(|event| event["agent"] == 1 && event["start"] == 2)
    });
    let live_status = rapid.status();
    assert!(
        live_status.ends_with(
            "1\t-\tmodel-under-test\trunning (1/3 restarts)\t2\t$0.00\t0\t0\t-\t0m\t-\n"
        ),
        "{live_status}"
    );
    assert_eq!(inbox_names(&rapid, 1), Vec::<String>::new());

    let before_second_crash = Instant::now();
    std::fs::write(rapid.root.join("release-2"), "").expect("release start 2");
    let output = finished(child);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        before_second_crash.elapsed() >= Duration::from_secs(6),
        "expected 2s + 4s crash backoff before starts 3 and 4, elapsed {:?}",
        before_second_crash.elapsed()
    );
    assert_eq!(rapid.end()["reason"], "agents_ended");

    let rapid_exits: Vec<Value> = rapid
        .events_named("agent_exit")
        .iter()
        .map(|event| {
            json!([
                event["exit"],
                event["then"],
                event["window_restarts"],
                event.get("wait_seconds").cloned().unwrap_or(Value::Null),
            ])
        })
        .collect();
    assert_eq!(
        rapid_exits,
        [
            json!([5, "restart", 1, 1]),
            json!([5, "restart", 2, 2]),
            json!([5, "restart", 3, 4]),
            json!([5, "ended", 3, Value::Null]),
        ]
    );
    let rapid_status = rapid.status();
    assert!(
        rapid_status.ends_with(
            "1\t-\tmodel-under-test\tended: exit 5 after 3 restarts\t4\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{rapid_status}"
    );
}

#[test]
fn restart_window_backoff_resets_after_healthy_work() {
    let reset = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1) exit 1 ;;
2)
    printf '{"event":"tool","at":%s,"command":"true","exit":0,"killed":false,"seconds":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    touch "$ROOT/reset-start2-ready"
    await test -e "$ROOT/release-reset-2"
    exit 1
    ;;
3) printf '{"event":"tool","at":%s,"command":"true","exit":0,"killed":false,"seconds":0}\n' "$(date +%s)" >> "$session/journal.jsonl"; exit 0 ;;
4) exit 1 ;;
*) exit 1 ;;
esac"#])
    .allow_restarts()
    .with_continue_wait(Some(1))
    .with("minutes", json!(5.0));
    let reset_child = reset.spawn();
    wait_for("reset start 2 ready", || {
        reset.root.join("reset-start2-ready").exists()
            && reset
                .events_named("agent_start")
                .iter()
                .any(|event| event["agent"] == 1 && event["start"] == 2)
    });
    let healthy_turn_observed = Instant::now();
    wait_for("4s healthy turn window", || {
        healthy_turn_observed.elapsed() >= Duration::from_secs(4)
    });
    std::fs::write(reset.root.join("release-reset-2"), "").expect("release reset start 2");
    let reset_out = finished(reset_child);
    assert!(
        reset_out.status.success(),
        "{}",
        String::from_utf8_lossy(&reset_out.stderr)
    );
    assert_eq!(reset.end()["reason"], "agents_ended");

    let reset_exits: Vec<Value> = reset
        .events_named("agent_exit")
        .iter()
        .map(|event| {
            json!([
                event["exit"],
                event["then"],
                event.get("window_restarts").cloned().unwrap_or(Value::Null),
                event.get("wait_seconds").cloned().unwrap_or(Value::Null),
            ])
        })
        .collect();
    assert_eq!(
        reset_exits,
        [
            json!([1, "restart", 1, 1]),
            json!([1, "restart", 2, 1]),
            json!([0, "continue", Value::Null, 1]),
            json!([1, "restart", 3, 1]),
            json!([1, "ended", 3, Value::Null]),
        ]
    );
    let reset_status = reset.status();
    assert!(
        reset_status.ends_with(
            "1\t-\tmodel-under-test\tended: exit 1 after 3 restarts\t5\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{reset_status}"
    );
}

#[test]
fn restart_window_waiting_restart_ignores_inbox_and_stops_at_deadline() {
    let swarm = Swarm::new(&["echo crash >&2; exit 1", "idle"])
        .allow_restarts()
        .with_continue_wait(Some(60))
        .with("minutes", json!(0.05));

    let child = swarm.spawn();
    wait_for("agent 1 waiting to restart", || {
        swarm.run.join("control.sock").exists()
            && swarm
                .events_named("agent_exit")
                .iter()
                .any(|event| event["agent"] == 1 && event["then"] == "restart")
    });
    let live_status = swarm.status();
    assert!(
        live_status.contains(
            "1\t-\tmodel-under-test\tstarting after exit 1 (1/3 restarts)\t1\t$0.00\t0\t0\t-\t-\t\"crash\"\n"
        ),
        "{live_status}"
    );

    let mod_out = swarm
        .command("modify")
        .args(["1", "--message", "Do not wake early."])
        .output()
        .expect("modify agent 1 message");
    assert!(
        mod_out.status.success(),
        "{}",
        String::from_utf8_lossy(&mod_out.stderr)
    );
    assert!(!inbox_names(&swarm, 1).is_empty());
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "time");
    let agent1_starts = swarm
        .events_named("agent_start")
        .iter()
        .filter(|event| event["agent"] == 1)
        .count();
    assert_eq!(
        agent1_starts, 1,
        "agent 1 must not respawn on inbox or deadline"
    );
    let ended_status = swarm.status();
    assert!(
        ended_status.contains("1\t-\tmodel-under-test\tstopped\t1\t$0.00\t0\t0\t-\t-\t\"crash\"\n"),
        "{ended_status}"
    );
}

#[test]
fn waiting_restart_retries_failed_leg_session_preparation_instead_of_running_without_session() {
    let swarm = Swarm::new(&[r#"
if [ -e "$ROOT/leg2-phase" ]; then
    [ -f "$session/task.md" ] && echo present > "$ROOT/leg2-has-task"
    [ -f answer ] && cp answer "$ROOT/leg2-seeded-answer"
    cat "$session"/inbox/*-modified.md > "$ROOT/leg2-replace-msg" 2>/dev/null || true
    printf '{"event":"model","at":%s,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' "$(date +%s)" >> "$session/journal.jsonl"
    echo 12 > answer
    n=$(submit answer)
    await judged "$n"
    ls "$session"/inbox/*-result-1.md > "$ROOT/leg2-got-inbox" 2>/dev/null || true
    touch "$ROOT/leg2-done"
    printf '{"event":"end","reason":"failed","fatal":true}\n' >> "$session/journal.jsonl"
    exit 1
fi
touch "$ROOT/leg1-ready"
idle
"#])
    .allow_restarts()
    .starting_record("50\n")
    .with_continue_wait(Some(1))
    .with("minutes", json!(5.0))
    .with("context_window_tokens", json!(10_000_000))
    .with(
        "prices",
        json!({ "input": 1.0, "cached_input": 0.5, "output": 2.0 }),
    );

    let child = swarm.spawn();
    wait_for("leg 1 ready and control socket bound", || {
        swarm.root.join("leg1-ready").exists() && swarm.run.join("control.sock").exists()
    });

    let baseline_answer = swarm.run.join("results/package/0/answer");
    std::fs::set_permissions(&baseline_answer, std::fs::Permissions::from_mode(0o000))
        .expect("chmod baseline unreadable");
    std::fs::write(swarm.root.join("leg2-phase"), "").expect("mark leg2 phase");

    let rep_out = swarm
        .command("replace")
        .args(["1", "--message", "carry-over-replace-msg"])
        .output()
        .expect("live replace during unreadable seed");
    assert!(
        rep_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rep_out.stderr)
    );

    wait_for("session_fault emitted after seed failure", || {
        swarm.events_named("agent_exit").iter().any(|ev| {
            ev["agent"] == 1 && ev["reason"] == "session_fault" && ev["then"] == "restart"
        })
    });
    assert!(
        !swarm.root.join("leg2-done").exists(),
        "agent must not start without an initialized session while seed is unreadable"
    );

    std::fs::set_permissions(&baseline_answer, std::fs::Permissions::from_mode(0o644))
        .expect("restore baseline permissions");

    wait_for(
        "leg 2 retried preparation, seeded, ran, metered spend, and received verdict",
        || swarm.root.join("leg2-done").exists(),
    );
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        swarm.root.join("leg2-has-task").exists(),
        "leg 2 must have task.md written by retried prepare_fresh_leg_session"
    );
    assert_eq!(read(&swarm.root.join("leg2-seeded-answer")), "50\n");
    assert_eq!(
        read(&swarm.root.join("leg2-replace-msg")),
        "carry-over-replace-msg\n"
    );
    assert!(
        !read(&swarm.root.join("leg2-got-inbox")).trim().is_empty(),
        "leg 2 must receive inbox verdict (requires has_session == true)"
    );
    assert_eq!(read(&swarm.run.join("agents/.leg-1")), "2\n");
    let end_spend = swarm.end()["spend_dollars"].as_f64().unwrap_or(0.0);
    assert!(
        (end_spend - 1.0).abs() < 1e-6,
        "leg 2 spend must be tracked (requires has_session == true), got {end_spend}"
    );
}

#[test]
fn deliver_to_agent_if_leg_does_not_fault_waiting_cap_reset_and_preserves_referee_reset() {
    let ref_script = r#"#!/bin/sh
if [ ! -e "$SMENOS_RUN/ref_fired" ]; then
    touch "$SMENOS_RUN/ref_fired"
    printf '{"actions":[{"kind":"reset_leg","agent":1,"reason":"pivot from tampered session"}]}\n'
else
    printf '{"actions":[]}\n'
fi
"#;
    let swarm = Swarm::new(&[r#"
if [ -e "$ROOT/in-leg2" ]; then
    touch "$ROOT/leg2-started"
    exit 1
fi
echo 'hold g1 10' > answer
submit answer >/dev/null || exit 2
await test -e "$PACKAGE/started-g1"
chmod 0500 "$session/inbox"
i=1
while [ "$i" -le 25 ]; do
    printf '{"event":"tool","at":1000,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
    i=$((i + 1))
done
touch "$ROOT/in-leg2"
idle
"#])
    .allow_restarts()
    .with_continue_wait(Some(1))
    .with("minutes", json!(5.0));

    let ref_dir = swarm.package.join("referee");
    std::fs::create_dir_all(&ref_dir).expect("create referee dir");
    let ref_path = ref_dir.join("run.sh");
    std::fs::write(&ref_path, ref_script).expect("write referee script");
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

    let child = swarm.spawn();
    wait_for("agent 1 waiting for cap reset from custom referee", || {
        swarm
            .events_named("agent_waiting_cap")
            .iter()
            .any(|ev| ev["agent"] == 1 && ev["leg"] == 1 && ev["reason"] == "referee")
    });

    std::fs::write(swarm.package.join("open-g1"), "").expect("release gated judge");
    wait_for("leg 2 started after deferred referee reset", || {
        swarm.root.join("leg2-started").exists()
    });
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        swarm.events_named("leg_reset").iter().any(|ev| {
            ev["agent"] == 1 && ev["from_leg"] == 1 && ev["leg"] == 2 && ev["reason"] == "referee"
        }),
        "expected deferred referee leg_reset to survive tampered inbox: {:?}",
        swarm.events()
    );
    assert!(
        swarm
            .events_named("agent_exit")
            .iter()
            .all(|ev| ev.get("reason").and_then(Value::as_str) != Some("session_fault")),
        "WaitingCapReset must not be faulted by verdict delivery: {:?}",
        swarm.events_named("agent_exit")
    );
}

#[test]
fn wrap_up_warning_delivery_does_not_falsely_quiesce_or_stall_run() {
    let swarm = Swarm::new(&[r#"
n=0
[ -f "$session/home/n" ] && n=$(cat "$session/home/n")
n=$((n + 1))
echo "$n" > "$session/home/n"
case "$n" in
1)
    printf '{"event":"tool","at":1000,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
    exit 0
    ;;
2)
    printf '{"event":"model","at":1001,"input_tokens":86000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
    exit 0
    ;;
3)
    ls "$session"/inbox/*-wrap-up-context.md > "$ROOT/saw-wrap-up"
    exit 1
    ;;
*)
    exit 1
    ;;
esac
"#])
    .with("minutes", json!(5.0))
    .with("context_window_tokens", json!(100_000));

    swarm.ended("agents_ended");
    assert!(
        !read(&swarm.root.join("saw-wrap-up")).trim().is_empty(),
        "agent must run turn 3 and see wrap-up warning instead of stalling on turn 2"
    );

    let fault_swarm = Swarm::new(&[r#"
n=0
[ -f "$session/home/n" ] && n=$(cat "$session/home/n")
n=$((n + 1))
echo "$n" > "$session/home/n"
case "$n" in
1)
    printf '{"event":"tool","at":1000,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
    chmod 0500 "$session/inbox"
    exit 1
    ;;
2)
    printf '{"event":"model","at":1001,"input_tokens":86000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
    exit 0
    ;;
*)
    exit 1
    ;;
esac
"#])
    .allow_restarts()
    .with("minutes", json!(5.0))
    .with("context_window_tokens", json!(100_000));

    fault_swarm.ended("agents_ended");
    assert!(
        fault_swarm
            .events_named("agent_exit")
            .iter()
            .any(|ev| ev.get("reason").and_then(Value::as_str) == Some("session_fault")),
        "expected session_fault from unwritable inbox rather than Stalled: {:?}",
        fault_swarm.events()
    );
}
