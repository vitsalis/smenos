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
fn a_reply_with_more_than_the_bound_left_is_continued() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
[ "$(wc -l < starts)" -eq 1 ] && exit 0
ls "$session"/inbox > inbox
exit 1"#])
    .with("minutes", json!(5.0));
    swarm.ended("agents_ended");
    assert_eq!(
        exits(&swarm),
        [json!([1, 0, "continue"]), json!([1, 1, "ended"])]
    );
    assert!(read(&swarm.work(1, "inbox")).ends_with("-continue.md\n"));
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.contains(&format!(
            "{END_FACT}- A reply without a tool call does not end your work: a message then tells you to continue, until the last 2 min of the run.\n- Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it.\n- The current record metadata (record.json), rejection log (rejected.json), and winning files are read-only in"
        )),
        "{task}"
    );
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
fn the_run_ends_when_every_agent_is_finished_or_failed_and_one_finished() {
    let swarm = Swarm::new(&[
        "echo 4 > answer; submit answer > /dev/null; exit 0",
        "exit 0",
        "echo broken >&2; exit 1",
    ]);
    swarm.ended("agents_finished");
    let mut ended = exits(&swarm);
    ended.sort_by_key(|exit| exit[0].as_u64());
    assert_eq!(
        ended,
        [
            json!([1, 0, "finished"]),
            json!([2, 0, "finished"]),
            json!([3, 1, "ended"])
        ]
    );
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 4.0));
    let status = swarm.status();
    assert!(
        status.starts_with("run\tended: agents_finished\n"),
        "{status}"
    );
    assert!(
        status.ends_with(
            "1\t-\tmodel-under-test\tfinished\t1\t$0.00\t1\t1\t4\t-\t-\n\
             2\t-\tmodel-under-test\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n\
             3\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\t\"broken\"\n"
        ),
        "{status}"
    );
}

#[test]
fn a_failure_inside_the_bound_is_still_restarted() {
    let swarm = Swarm::new(&["echo start >> starts; exit 5"]).allow_restarts();
    swarm.ended_failed("agents_ended");
    assert_eq!(
        exits(&swarm),
        [
            json!([1, 5, "restart"]),
            json!([1, 5, "restart"]),
            json!([1, 5, "restart"]),
            json!([1, 5, "ended"])
        ]
    );
}

#[test]
fn a_short_run_inside_the_continue_bound_finishes_on_exit_zero() {
    let swarm = Swarm::new(&["exit 0"]).with("minutes", json!(0.5));
    swarm.ended("agents_finished");
    assert_eq!(exits(&swarm), [json!([1, 0, "finished"])]);
    assert_eq!(swarm.events_named("agent_start").len(), 1);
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
fn an_agent_that_fails_without_a_word_is_shown_as_such() {
    let swarm = Swarm::new(&["exit 1", "echo; exit 1"]);
    swarm.ended_failed("agents_ended");
    let exits = swarm.events_named("agent_exit");
    assert_eq!(exits.len(), 2);
    for exit in &exits {
        assert!(exit.get("output_last_line").is_some_and(Value::is_null));
    }
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             2\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"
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
fn the_time_limit_stops_the_run() {
    let swarm = Swarm::new(&["idle"]).with("minutes", json!(0.05));
    swarm.ended("time");
    assert!(
        swarm
            .status()
            .ends_with("1\t-\tmodel-under-test\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n")
    );
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
}

#[test]
fn end_warning_is_not_sent_or_accepted_in_config() {
    let rejected = Swarm::new(&["idle"]).with("end_warning_minutes", json!(0.5));
    let err = rejected.refused();
    assert!(err.contains("unknown field `end_warning_minutes`"), "{err}");

    let swarm = Swarm::new(&["idle"]).with("minutes", json!(0.05));
    swarm.ended("time");
    assert!(swarm.events_named("end_warning").is_empty());
    assert_eq!(inbox_names(&swarm, 1), Vec::<String>::new());
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    assert!(!task.contains("A message arrives in your inbox"), "{task}");
    assert!(!task.contains("UTC"), "{task}");
}

#[test]
fn an_interrupt_or_a_termination_stops_the_run_after_judging_what_was_submitted() {
    for name in ["INT", "TERM"] {
        let swarm = Swarm::new(&["echo gate > answer; submit answer > number; idle"]);
        let child = swarm.spawn();
        wait_for("the submission", || {
            swarm.work(1, "number").exists() && read(&swarm.work(1, "number")) == "1\n"
        });
        signal(&child, name);
        let mut child = child;
        assert!(exited(&mut child).signal().is_some());
        std::fs::write(swarm.package.join("open"), "").expect("open the gate");
        swarm.wait_end("interrupted");
        assert_eq!(swarm.result("1", 1), valid(1, json!(1), 1.0));
        assert_eq!(read(&swarm.run.join("record/answer")), "gate\n");
    }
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
    wait_for("the supervisor's exit", || {
        swarm.refused().contains(
            "already ran; continue it with `smenos continue`, or start a new run in a new directory",
        )
    });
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
    assert_eq!(
        read(&swarm.run.join("agents/2/task.md")),
        format!(
            "Find the smallest number.\n\n## Facts\n\n\
             - The problem package is in /package.\n\
             - Commands start in {}. Keep your files there or in /tmp.\n\
             - `submit <file>...` sends files to the judge as one submission, prints its number and returns at once (if you already have an unstarted queued submission, it is automatically retracted and replaced); the verdict arrives in your inbox and is listed by `results`.\n\
             - `results` lists your settled submissions from this leg, newest first.\n\
             {}\
             - A reply without a tool call ends your work: no message tells you to continue.\n\
             - A job you leave running in the background is stopped when you reply without a tool call.\n\
             - Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it.\n\
             - The current record metadata (record.json), rejection log (rejected.json), and winning files are read-only in /baton ($SMENOS_BATON).\n\
             - The machine has {} CPUs.\n",
            swarm.run.join("agents/2/work").display(),
            END_FACT,
            cpus()
        )
    );
}

#[test]
fn under_bwrap_sharing_none_mounts_only_the_agents_own_results() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer; n=$(submit answer); await judged "$n"
touch "$session/judged"
idle"#,
        r#"
echo 4 > answer; n=$(submit answer); await judged "$n"
ls "$SMENOS_RUN" > seen
results > listing
touch done
idle"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with("baton", json!("blind"));
    let child = swarm.spawn();
    wait_for("both agents", || {
        swarm.run.join("agents/1/judged").exists() && swarm.work(2, "done").exists()
    });
    assert_eq!(read(&swarm.work(2, "seen")), "agents\nbin\nsubmit\n");
    let listing = read(&swarm.work(2, "listing"));
    assert_eq!(
        listing,
        "number\tverdict\tmeasure\trecord\tfeedback\n1\tvalid\t4\trecord\t\"ok\"\n"
    );
    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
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
fn under_bwrap_a_command_finds_no_trace_by_path() {
    let swarm = Swarm::new(&[r#"
echo '{"traced":true}'
ls "$SMENOS_RUN" > listing
ls "$SMENOS_RUN/traces" > traces 2>&1
cat "$SMENOS_RUN/traces/1.jsonl" > trace 2>&1
(echo forged >> "$SMENOS_RUN/traces/1.jsonl") 2>/dev/null && touch forged
exit 1"#])
    .with("sandbox", json!("bwrap"));
    swarm.ended_failed("agents_ended");
    assert_eq!(
        read(&swarm.run.join("traces/1.jsonl")),
        "{\"traced\":true}\n"
    );
    let listing = read(&swarm.work(1, "listing"));
    assert!(!listing.contains("traces"), "{listing}");
    assert!(listing.contains("agents"), "{listing}");
    for name in ["traces", "trace"] {
        let found = read(&swarm.work(1, name));
        assert!(found.ends_with("No such file or directory\n"), "{found}");
    }
    assert!(!swarm.work(1, "forged").exists());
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
fn restart_window_spaced_failures_survive_and_status_tracks_window_and_total() {
    for key in [
        "restarts_max",
        "restart_window_minutes",
        "continue_minutes_min",
        "continue_wait_seconds",
    ] {
        let err = Swarm::new(&["exit 1"]).with(key, json!(1)).refused();
        assert!(err.contains("unknown field"), "key={key} err={err}");
    }

    let swarm = Swarm::new(&[r#"
echo start >> starts
n=$(wc -l < starts)
if [ "$n" -eq 3 ]; then
    touch "$ROOT/start3-ready"
    await test -e "$ROOT/release-3"
fi
exit 1"#])
    .allow_restarts();

    let child = swarm.spawn();
    wait_for("start 3 ready", || swarm.root.join("start3-ready").exists());
    let live_status = swarm.status();
    assert!(
        live_status
            .contains("1\t-\tmodel-under-test\trunning (2/3 restarts)\t3\t$0.00\t0\t0\t-\t0m\t-\n"),
        "{live_status}"
    );

    std::fs::write(swarm.root.join("release-3"), "").expect("release start 3");
    let output = finished(child);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");

    let observed: Vec<Value> = swarm
        .events_named("agent_exit")
        .iter()
        .map(|event| json!([event["exit"], event["then"], event["window_restarts"]]))
        .collect();
    assert_eq!(
        observed,
        [
            json!([1, "restart", 1]),
            json!([1, "restart", 2]),
            json!([1, "restart", 3]),
            json!([1, "ended", 3]),
        ]
    );
    let ended_status = swarm.status();
    assert!(
        ended_status.ends_with(
            "1\t-\tmodel-under-test\tended: exit 1 after 3 restarts\t4\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{ended_status}"
    );
}

#[test]
fn restart_window_rapid_crash_loop_applies_backoff_and_resets_after_healthy_work() {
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
    wait_for("start 2 ready", || rapid.root.join("start2-ready").exists());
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
        .with("minutes", json!(0.08));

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
fn restart_window_preserves_zero_restarts_continue_and_usage_limit() {
    let limit = Swarm::new(&["echo quota >&2; exit 3"])
        .allow_restarts()
        .with_continue_wait(Some(60));
    limit.ended("usage_limit");
    let limit_exits = limit.events_named("agent_exit");
    assert_eq!(limit_exits.len(), 1);
    assert_eq!(limit_exits[0]["then"], "usage_limit");
    assert!(limit_exits[0].get("window_restarts").is_none());
    assert!(limit_exits[0].get("wait_seconds").is_none());

    let finished_run = Swarm::new(&["exit 0"]).with("minutes", json!(1.0));
    finished_run.ended("agents_finished");
    let finished_exits = finished_run.events_named("agent_exit");
    assert_eq!(finished_exits.len(), 1);
    assert_eq!(finished_exits[0]["then"], "finished");
    assert!(finished_exits[0].get("window_restarts").is_none());
    assert!(finished_exits[0].get("wait_seconds").is_none());
}
