use super::*;

#[test]
fn a_better_submission_becomes_the_record_and_a_worse_or_invalid_one_does_not() {
    let swarm = Swarm::new(&[r#"
for answer in 5 7 bad 3; do echo "$answer" > answer; n=$(submit answer); echo "$n" >> submitted; await judged "$n"; done
results > listing
exit 1"#]);
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "submitted")), "1\n2\n3\n4\n");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(swarm.result("1", 2), valid(2, json!(1), 7.0));
    assert_eq!(invalid_notes(&swarm.result("1", 3)), "bad answer");
    assert_eq!(swarm.result("1", 4), valid(4, json!(1), 3.0));
    assert_eq!(read(&swarm.run.join("results/1/2/answer")), "7\n");
    assert_eq!(read(&swarm.run.join("record/answer")), "3\n");
    let records: Vec<u64> = swarm
        .events_named("record")
        .iter()
        .map(|event| event["number"].as_u64().expect("a number"))
        .collect();
    assert_eq!(records, [1, 4]);
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tfeedback\n\
         4\tvalid\t3\trecord\t\"ok\"\n\
         3\tinvalid\t-\t-\t\"bad answer\"\n\
         2\tvalid\t7\t-\t\"ok\"\n\
         1\tvalid\t5\t-\t\"ok\"\n"
    );
    let status = swarm.status();
    assert!(status.starts_with("run\tended: agents_ended\n"), "{status}");
    assert!(status.contains("\nspend\t$0.00 / $10.00\n"), "{status}");
    assert!(status.contains("\nsubmissions\t4\n"), "{status}");
    assert!(
        status.contains("\nrecord\tresult 4, agent 1, measure 3\n"),
        "{status}"
    );
    assert!(
        status.ends_with(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t4\t3\t3\t-\tnone\n"
        ),
        "{status}"
    );
}

#[test]
fn a_starting_record_is_result_zero_and_holds_until_beaten() {
    let swarm = Swarm::new(&[r#"
echo 9 > answer; n=$(submit answer); await judged "$n"
echo 10 > answer; n=$(submit answer); await judged "$n"
results > listing
exit 1"#])
    .starting_record("9\n");
    swarm.ended("agents_ended");
    assert_eq!(swarm.result("package", 0), valid(0, Value::Null, 9.0));
    assert_eq!(swarm.events_named("record").len(), 1);
    assert_eq!(read(&swarm.run.join("record/answer")), "9\n");
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tfeedback\n\
         2\tvalid\t10\t-\t\"ok\"\n\
         1\tvalid\t9\t-\t\"ok\"\n"
    );
    let status = swarm.status();
    assert!(
        status.contains(
            "\nsubmissions\t2\n\
             record\tresult 0, agent package, measure 9\n"
        ),
        "{status}"
    );
    assert!(
        status.contains(
            "\n1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t2\t2\t9\t"
        ),
        "{status}"
    );
}

#[test]
fn the_end_of_the_run_is_set_after_the_starting_record_is_judged() {
    let now_secs = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs()
    };
    let swarm = Swarm::new(&["exit 1"]).starting_record("gate\n");
    let before_spawn = now_secs();
    let child = swarm.spawn();
    wait_for("the starting record's judge", || {
        swarm.run.join("results/package/0/answer").exists()
    });
    assert!(!swarm.run.join("agents").exists());
    assert!(!swarm.run.join("journal.jsonl").exists());
    wait_for("wall clock advances past spawn second", || {
        now_secs() >= before_spawn + 2
    });
    let gate_released_at = now_secs();
    std::fs::write(swarm.package.join("open"), "").expect("open the gate");
    let output = finished(child);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("all agents failed with 0 tool calls"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    let start_ev = &swarm.events_named("start")[0];
    let start_at = start_ev["at"].as_u64().expect("start at");
    let ends_at = start_ev["ends_at"].as_u64().expect("start ends_at");
    assert!(
        start_at >= gate_released_at,
        "start.at ({start_at}) must be recorded after baseline gate release ({gate_released_at}), spawn was at {before_spawn}"
    );
    assert_eq!(
        ends_at,
        start_at + (MINUTES as u64) * 60,
        "ends_at must be computed from post-baseline start_at"
    );
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
}

#[test]
fn a_starting_record_the_judge_rejects_refuses_the_run() {
    let swarm = Swarm::new(&["exit 1"]).starting_record("bad\n");
    let error = swarm.refused();
    assert!(
        error.contains("the judge does not accept the package's baseline (bad answer); fix"),
        "{error}"
    );
    assert!(!swarm.run.join("journal.jsonl").exists());
    std::fs::write(swarm.package.join("baseline/answer"), "9\n").expect("fix the record");
    swarm.ended_failed("agents_ended");
}

#[test]
fn a_judge_withdraws_earlier_results_and_the_record_is_found_again() {
    let swarm = Swarm::new(&[r#"
for answer in 5 7 3 "withdraw 8 [3]" "withdraw 6 [1]" run; do echo "$answer" > answer; n=$(submit answer); echo "$n" >> submitted; await judged "$n"; done
results > listing
exit 1"#]);
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "submitted")), "1\n2\n3\n4\n5\n6\n");
    assert_eq!(swarm.result("1", 1), withdrawn(1, json!(1), 5.0, 5));
    assert_eq!(swarm.result("1", 2), valid(2, json!(1), 7.0));
    assert_eq!(swarm.result("1", 3), withdrawn(3, json!(1), 3.0, 4));
    assert_eq!(
        swarm.result("1", 4),
        valid_withdrawing(4, json!(1), 8.0, &[3])
    );
    assert_eq!(
        swarm.result("1", 5),
        valid_withdrawing(5, json!(1), 6.0, &[1])
    );
    let changes: Vec<Value> = swarm
        .events()
        .into_iter()
        .filter(|event| event["event"] == "withdrawn" || event["event"] == "record")
        .map(|mut event| {
            event
                .as_object_mut()
                .expect("an event object")
                .remove("at")
                .expect("a time");
            event
        })
        .collect();
    assert_eq!(
        changes,
        [
            json!({"event": "record", "number": 1, "agent": 1, "measure": 5.0}),
            json!({"event": "record", "number": 3, "agent": 1, "measure": 3.0}),
            json!({"event": "withdrawn", "number": 3, "agent": 1, "withdrawn_by": 4}),
            json!({"event": "record", "number": 1, "agent": 1, "measure": 5.0}),
            json!({"event": "withdrawn", "number": 1, "agent": 1, "withdrawn_by": 5}),
            json!({"event": "record", "number": 5, "agent": 1, "measure": 6.0}),
        ]
    );
    assert!(swarm.events_named("record_none").is_empty());
    assert_eq!(read(&swarm.run.join("record/answer")), "withdraw 6 [1]\n");
    assert_eq!(
        read(&swarm.work(1, "listing")),
        format!(
            "number\tverdict\tmeasure\trecord\tfeedback\n\
             6\tinvalid\t-\t-\t\"run {} 6\"\n\
             5\tvalid\t6\trecord\t\"ok\"\n\
             4\tvalid\t8\t-\t\"ok\"\n\
             3\twithdrawn\t3\t-\t\"ok\"\n\
             2\tvalid\t7\t-\t\"ok\"\n\
             1\twithdrawn\t5\t-\t\"ok\"\n",
            swarm.run.display()
        )
    );
    let status = swarm.status();
    assert!(
        status.contains(
            "\nsubmissions\t6\n\
             record\tresult 5, agent 1, measure 6\n"
        ),
        "{status}"
    );
    assert!(
        status.contains(
            "\n1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t6\t3\t6\t"
        ),
        "{status}"
    );
}

#[test]
fn valid_withdrawal_supersedes_starting_record_while_invalid_withdrawal_is_invalid_output() {
    let swarm = Swarm::new(&[
        r#"
echo "refute [0]" > answer; n=$(submit answer); await judged "$n"
touch $ROOT/refute-done
await test -e $ROOT/go
echo "withdraw 12 [0]" > answer; n=$(submit answer); await judged "$n"
touch $ROOT/replaced-zero
await test -e $ROOT/two-heard
exit 1"#,
        r#"
await test -e $ROOT/replaced-zero
cp "$SMENOS_BATON/record.json" seen_record.json
touch $ROOT/two-heard
exit 1"#,
    ])
    .starting_record("9\n");
    let child = swarm.spawn();
    wait_for("invalid refute settled as invalid_output", || {
        swarm.root.join("refute-done").exists()
    });
    assert_eq!(swarm.result("package", 0), valid(0, Value::Null, 9.0));
    assert!(fault_notes(&swarm.result("1", 1), "invalid_output").contains("withdraws"));
    assert_eq!(
        record_file_names(&swarm),
        ["answer", "record.json", "rejected.json"]
    );
    std::fs::write(swarm.root.join("go"), "").expect("let agent 1 go on");
    finished(child);
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert_eq!(
        swarm.result("package", 0),
        withdrawn(0, Value::Null, 9.0, 2)
    );
    assert_eq!(
        swarm.result("1", 2),
        valid_withdrawing(2, json!(1), 12.0, &[0])
    );
    assert_eq!(
        record_file_names(&swarm),
        ["answer", "record.json", "rejected.json"]
    );
    assert_eq!(read(&swarm.run.join("record/answer")), "withdraw 12 [0]\n");
    let seen_record: Value =
        serde_json::from_str(&read(&swarm.work(2, "seen_record.json"))).expect("seen record.json");
    assert_eq!(seen_record, json!({"id": 2, "measure": 12.0}));
    let status = swarm.status();
    assert!(
        status.contains("\nrecord\tresult 2, agent 1, measure 12\n"),
        "{status}"
    );
}

#[test]
fn a_wrong_withdraws_list_causes_invalid_withdrawal_fault_and_withdraws_nothing() {
    let swarm = Swarm::new(&[r#"
for answer in 5 bad "withdraw 1 [9]" "withdraw 1 [4]" "withdraw 1 [2]" "withdraw 1 [1,1]" \
    "withdraw 8 [1]" "withdraw 9 [1]"; do
    echo "$answer" > answer; n=$(submit answer); await judged "$n"
done
exit 1"#]);
    swarm.ended("agents_ended");
    for (number, why) in [
        (3, "there is no result 9"),
        (4, "4 is the submission being judged"),
        (5, "result 2 is invalid"),
        (6, "it names 1 twice"),
        (8, "result 1 was already withdrawn by submission 7"),
    ] {
        assert_eq!(
            fault_notes(&swarm.result("1", number), "invalid_withdrawal"),
            format!(
                "the judge's `withdraws` is wrong: {why}; it lists the numbers of earlier results that are valid, each once"
            )
        );
    }
    assert_eq!(
        swarm.result("1", 7),
        valid_withdrawing(7, json!(1), 8.0, &[1])
    );
    assert_eq!(swarm.result("1", 1), withdrawn(1, json!(1), 5.0, 7));
    let withdrawn_by: Vec<u64> = swarm
        .events_named("withdrawn")
        .iter()
        .map(|event| event["withdrawn_by"].as_u64().expect("a number"))
        .collect();
    assert_eq!(withdrawn_by, [7]);
    assert_eq!(swarm.events_named("record").len(), 2);
    assert!(swarm.events_named("record_none").is_empty());
    assert_eq!(read(&swarm.run.join("record/answer")), "withdraw 8 [1]\n");
}

#[test]
fn submit_returns_the_number_at_once_and_delivers_the_verdict_to_the_inbox() {
    let swarm = Swarm::new(&[r#"
echo gate > answer
submit answer > submitted
touch returned
take_inbox result-1 inbox_verdict
results > listing
exit 1"#]);
    let child = swarm.spawn();
    wait_for("submit to return with the number", || {
        swarm.work(1, "returned").exists()
    });
    assert_eq!(read(&swarm.work(1, "submitted")), "1\n");
    assert!(!swarm.run.join("results/1/1.json").exists());
    assert_eq!(inbox_names(&swarm, 1), Vec::<String>::new());
    std::fs::write(swarm.package.join("open"), "").expect("open the gate");
    finished(child);
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert_eq!(
        read(&swarm.work(1, "inbox_verdict")),
        "Submission 1 is valid (record): measure 1. Feedback: \"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tfeedback\n\
         1\tvalid\t1\trecord\t\"ok\"\n"
    );
}

#[test]
fn a_submission_that_cannot_be_judged_is_refused_with_what_to_do() {
    let swarm = Swarm::new(&[r#"
mkdir folder other; echo 1 > answer; echo 2 > other/answer
submit 2> none
submit absent 2> missing
submit folder 2> folder-refused
submit answer other/answer 2> twice
mkdir -p "$SMENOS_RUN/submit/1/by-hand.tmp/nested"
mv "$SMENOS_RUN/submit/1/by-hand.tmp" "$SMENOS_RUN/submit/1/by-hand"
await test -e "$SMENOS_RUN/submit/1/by-hand.reply"
cat "$SMENOS_RUN/submit/1/by-hand.reply" > by-hand-reply
rm -f "$SMENOS_RUN/submit/1/by-hand.reply"
exit 1"#]);
    swarm.ended_failed("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "none")),
        "smenos: no file was named; use `submit <file>...`\n"
    );
    assert!(read(&swarm.work(1, "missing")).ends_with("; name files that exist\n"));
    assert_eq!(
        read(&swarm.work(1, "folder-refused")),
        "smenos: folder is not a regular file; name each file to submit\n"
    );
    assert_eq!(
        read(&swarm.work(1, "twice")),
        "smenos: two files are named answer; the judge gets the files by name in one directory, so rename one\n"
    );
    let reply: Value =
        serde_json::from_str(&read(&swarm.work(1, "by-hand-reply"))).expect("by-hand reply json");
    assert_eq!(reply["status"], "error", "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .expect("error string")
            .contains("request.json"),
        "{reply}"
    );
    assert!(!swarm.run.join("results/1/1.json").exists());
    assert_eq!(record_file_names(&swarm), ["rejected.json"]);
}

#[test]
fn baton_blind_hides_the_results_and_the_record_of_others() {
    let single_dir_blind = Swarm::new(&["exit 1"]).with("baton", json!("blind"));
    assert!(
        single_dir_blind
            .refused()
            .contains("\"blind\" slots are unsupported on single-direction objectives")
    );

    let one_metric_judge =
        r#"echo "{\"status\":\"valid\",\"score\":{\"m\":$(cat answer)},\"feedback\":\"ok\"}""#;
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer; submit answer
await judged 1
touch $ROOT/one-judged
await test -e $ROOT/two-listed
results > listing
exit 1"#,
        r#"
await test -e $ROOT/one-judged
echo 4 > answer; submit answer
await judged 1
results > listing
touch $ROOT/two-listed
exit 1"#,
    ])
    .with("baton", json!("blind"))
    .manifest_json(json!({
        "objective": { "kind": "pareto-frontier", "metrics": { "m": "lower" } },
        "judge": {
            "sandbox": "none",
            "command": one_metric_judge,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmetrics\tfrontier\tfeedback\n1\tvalid\tm=5\tfrontier\t\"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "listing")),
        "number\tverdict\tmetrics\tfrontier\tfeedback\n1\tvalid\tm=4\tfrontier\t\"ok\"\n"
    );
    assert_eq!(
        read(&swarm.run.join("agents/2/task.md")),
        format!(
            "Find the smallest number.\n\n## Facts\n\n\
             - The problem package is in {}.\n\
             - Commands start in {}. Keep your files there.\n\
             - `submit <file>...` sends files to the judge as one submission, prints its number and returns at once (if you already have an unstarted queued submission, it is automatically retracted and replaced); the verdict arrives in your inbox and is listed by `results`.\n\
             - `results` lists your settled submissions from this leg, newest first.\n\
             {}\
             - A reply without a tool call ends your work: no message tells you to continue.\n\
             - Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it.\n\
             - The machine has {} CPUs.\n",
            swarm.package.display(),
            swarm.run.join("agents/2/work").display(),
            END_FACT,
            cpus()
        )
    );
}

#[test]
fn baton_blind_verdict_inbox_does_not_leak_another_agents_better_record() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer; submit answer > /dev/null
take_inbox result-1 verdict1
touch $ROOT/one-judged
exit 1"#,
        r#"
await test -e $ROOT/one-judged
echo 10 > answer; submit answer > /dev/null
take_inbox result-1 verdict1
echo 7 > answer; submit answer > /dev/null
take_inbox result-2 verdict2
exit 1"#,
    ])
    .starting_record("8\n")
    .with("baton", json!("blind"))
    .manifest_json(json!({
        "objective": { "kind": "pareto-frontier", "metrics": { "m": "lower" } },
        "judge": {
            "sandbox": "none",
            "command": r#"echo "{\"status\":\"valid\",\"score\":{\"m\":$(cat answer)},\"feedback\":\"ok\"}""#,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "verdict1")),
        "Submission 1 is valid: m=5. Feedback: \"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict1")),
        "Submission 1 is valid: m=10. Feedback: \"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict2")),
        "Submission 2 is valid: m=7. Feedback: \"ok\"\n"
    );
    assert_eq!(read(&swarm.run.join("frontier/1/answer")), "5\n");
}

#[test]
fn a_wrong_configuration_is_refused_with_what_to_do() {
    for (key, value, expected) in [
        (
            "package",
            json!("package"),
            "relative paths in config.json resolve relative to the run directory",
        ),
        ("agents", json!(0), "agents is 0; give at least one agent"),
        (
            "agents",
            json!([]),
            "agents is empty; give at least one agent",
        ),
        (
            "agents",
            json!([{"name": "", "brief": "/tmp/brief.md"}]),
            "an agent has an empty name",
        ),
        (
            "agents",
            json!([{"name": "-", "brief": "/tmp/brief.md"}]),
            "agent name \"-\" is reserved",
        ),
        (
            "agents",
            json!([{"name": "scout one", "brief": "/tmp/brief.md"}]),
            "whitespace or control",
        ),
        (
            "agents",
            json!([{"name": "scout", "count": 0}]),
            "agent \"scout\" has count 0; give at least one",
        ),
        (
            "agents",
            json!([{"name": "scout", "brief": "brief.md"}]),
            "cannot read",
        ),
        (
            "minutes",
            json!(0),
            "minutes is 0; give a number above zero",
        ),
        (
            "bash_timeout_seconds",
            json!(0),
            "bash_timeout_seconds is 0; give seconds above zero",
        ),
        (
            "context_window_tokens",
            json!(0),
            "context_window_tokens is 0; give tokens above zero",
        ),
        (
            "agent_memory_bytes",
            json!(0),
            "agent_memory_bytes is 0; give bytes above zero",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).with(key, value);
        let error = swarm.refused();
        assert!(error.contains(expected), "{key}: {error}");
        assert!(!swarm.run.join("journal.jsonl").exists());
    }
    let mut swarm = Swarm::new(&["exit 1"]);
    swarm
        .config
        .as_object_mut()
        .expect("a config object")
        .remove("model");
    let error = swarm.refused();
    assert!(
        error.contains("model is required when agents is a number"),
        "{error}"
    );
    assert!(!swarm.run.join("journal.jsonl").exists());

    let mut swarm = Swarm::new(&["exit 1"]);
    swarm
        .config
        .as_object_mut()
        .expect("a config object")
        .remove("prices");
    let error = swarm.refused();
    assert!(
        error.contains("prices is required when agents is a number"),
        "{error}"
    );
    assert!(!swarm.run.join("journal.jsonl").exists());
}

#[test]
fn an_agent_brief_that_is_not_readable_text_is_refused() {
    for (contents, expected) in [
        (
            None,
            "cannot read BRIEF: No such file or directory (os error 2); give agent \"scout\" a readable UTF-8 brief",
        ),
        (
            Some(&b"\xff\xfe"[..]),
            "BRIEF is not UTF-8 text; give agent \"scout\" a readable UTF-8 brief",
        ),
        (
            Some(&b" \n\t\n"[..]),
            "BRIEF is blank; write the brief of agent \"scout\" in it",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]);
        let path = swarm.root.join("brief.md");
        if let Some(contents) = contents {
            std::fs::write(&path, contents).expect("write the brief");
        }
        let swarm = swarm.with("agents", json!([{ "name": "scout", "brief": path }]));
        let error = swarm.refused();
        let expected = expected.replace("BRIEF", &path.display().to_string());
        assert!(error.contains(&expected), "{error}");
        assert!(!swarm.run.join("agents").exists());
        assert!(!swarm.run.join("journal.jsonl").exists());
    }
}

#[test]
fn bwrap_preflight_respects_config_referee_override_and_rejects_system_package_for_bwrap_judge() {
    let tmp_root =
        std::env::temp_dir().join(format!("smenos-bug125-override-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_root);
    let tmp_run = tmp_root.join("run");
    std::fs::create_dir_all(&tmp_run).expect("create /tmp run dir");

    let swarm = Swarm::new(&[
        r#"printf '{"event":"tool","at":1000,"command":"true","exit":0}\n' >> "$session/journal.jsonl"; exit 1"#,
    ])
    .with("sandbox", json!("none"));
    let ref_dir = swarm.package.join("referee");
    std::fs::create_dir_all(&ref_dir).expect("create referee dir");
    let ref_path = ref_dir.join("run.sh");
    std::fs::write(&ref_path, "#!/bin/sh\nprintf '{\"actions\":[]}\\n'\n").expect("write referee");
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
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    let mut cfg = swarm.config.clone();
    cfg["referee"] = json!("relay");
    std::fs::write(tmp_run.join("config.json"), cfg.to_string()).expect("write tmp config");
    let override_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
        .env(
            "SMENOS_TEST_AGENT_PROGRAM",
            swarm.test_agent_program.as_ref().expect("agent program"),
        )
        .env("SMENOS_TEST_CONTINUE_WAIT_SECONDS", "0")
        .args(["run", tmp_run.to_str().expect("utf8 tmp run")])
        .stdin(Stdio::null())
        .output()
        .expect("run with config referee override");
    let _ = std::fs::remove_dir_all(&tmp_root);
    assert!(
        override_out.status.success(),
        "overriding bwrap manifest referee to none must not require bwrap: {}",
        String::from_utf8_lossy(&override_out.stderr)
    );

    if Path::new("/dev/shm").is_dir() {
        struct CleanDir(PathBuf);
        impl Drop for CleanDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let shm_pkg = CleanDir(PathBuf::from(format!(
            "/dev/shm/smenos-bug125-pkg-{}",
            std::process::id()
        )));
        let _ = std::fs::remove_dir_all(&shm_pkg.0);
        std::fs::create_dir_all(&shm_pkg.0).expect("create /dev/shm pkg");
        std::fs::write(shm_pkg.0.join("brief.md"), PROBLEM).expect("write brief");
        std::fs::write(
            shm_pkg.0.join("manifest.json"),
            json!({
                "objective": { "kind": "single-direction", "direction": "lower" },
                "judge": {
                    "sandbox": "bwrap",
                    "command": JUDGE,
                    "concurrency": 1,
                    "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                    "memory_bytes": 67108864,
                },
            })
            .to_string(),
        )
        .expect("write shm manifest");

        let host_agent_swarm = Swarm::new(&["exit 1"])
            .with("sandbox", json!("none"))
            .with("package", json!(&shm_pkg.0));
        let err = host_agent_swarm.refused();
        assert!(
            err.contains("overlaps a system directory"),
            "bwrap judge under sandbox=none must reject package overlapping system dir: {err}"
        );

        let drain_swarm = Swarm::new(&[
            r#"printf '{"event":"tool","at":1000,"command":"true","exit":0}\n' >> "$session/journal.jsonl"; exit 1"#,
        ])
        .with("sandbox", json!("none"));
        drain_swarm.ended("agents_ended");
        let drain_swarm = drain_swarm.with("package", json!(&shm_pkg.0));
        let drain_err = drain_swarm.refuses("drain", &[]);
        assert!(
            drain_err.contains("overlaps a system directory"),
            "smenos drain with bwrap judge must reject package overlapping system dir: {drain_err}"
        );
    }
}

#[test]
fn budget_dollars_enforces_exact_ieee754_underflow_boundary() {
    let swarm = Swarm::new(&[r#"
printf '{"event":"model","at":1000,"input_tokens":50000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
idle
"#])
    .with("minutes", json!(5.0))
    .with("budget_dollars", json!(0.46))
    .with(
        "prices",
        json!({ "input": 9.2, "cached_input": 0.5, "output": 2.0 }),
    );

    swarm.ended("budget");
    let continue_err = swarm.refuses("continue", &[]);
    assert!(
        continue_err.contains("raise budget_dollars"),
        "continue must also enforce IEEE-754 budget_dollars boundary: {continue_err}"
    );
}

#[test]
fn pareto_frontier_leg_seeding_preserves_frontier_json_and_rejected_json_files() {
    let judge_cmd = r#"
if [ -f frontier.json ] && [ -f rejected.json ]; then
    printf '{"status":"valid","score":{"latency":1.0,"memory":2.0},"feedback":"ok"}\n'
else
    printf '{"status":"invalid","feedback":"missing files"}\n'
fi
"#;
    let swarm = Swarm::new(&[r#"
if [ -e "$ROOT/leg2" ]; then
    [ -f frontier.json ] && cp frontier.json "$ROOT/seeded-frontier.json"
    [ -f rejected.json ] && cp rejected.json "$ROOT/seeded-rejected.json"
    cp "$session/task.md" "$ROOT/leg2-task.md"
    exit 1
fi
printf '{"custom":"frontier-data"}\n' > frontier.json
printf '{"custom":"rejected-data"}\n' > rejected.json
n=$(submit frontier.json rejected.json)
await judged "$n"
touch "$ROOT/leg1-ready"
idle
"#])
    .with("minutes", json!(5.0))
    .manifest_json(json!({
        "objective": {
            "kind": "pareto-frontier",
            "metrics": {
                "latency": "lower",
                "memory": "lower"
            }
        },
        "judge": {
            "sandbox": "none",
            "command": judge_cmd,
            "concurrency": 1,
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": 67108864,
        },
    }));

    let child = swarm.spawn();
    wait_for("leg 1 frontier submission settled", || {
        swarm.root.join("leg1-ready").exists() && swarm.run.join("control.sock").exists()
    });
    std::fs::write(swarm.root.join("leg2"), "").expect("mark leg2");
    swarm.replace(1);
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        read(&swarm.root.join("seeded-frontier.json")),
        "{\"custom\":\"frontier-data\"}\n"
    );
    assert_eq!(
        read(&swarm.root.join("seeded-rejected.json")),
        "{\"custom\":\"rejected-data\"}\n"
    );
    let leg2_task = read(&swarm.root.join("leg2-task.md"));
    assert!(
        leg2_task.contains("seeded with the files of frontier entry 1"),
        "{leg2_task}"
    );
}

#[test]
fn withdrawal_reverting_to_baseline_updates_baton_move_accounting_and_continue_telemetry() {
    let ref_script = r#"#!/bin/sh
cat > "$SMENOS_RUN/ref_input.json"
printf '{"actions":[]}\n'
"#;
    let swarm = Swarm::new(&[r#"
if [ -e "$ROOT/part2" ]; then
    i=1
    while [ "$i" -le 25 ]; do
        printf '{"event":"tool","at":2000,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
        i=$((i + 1))
    done
    await test -e "$SMENOS_RUN/ref_input.json"
    exit 1
fi
printf '{"event":"model","at":1000,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
echo 5 > answer
n=$(submit answer)
await judged "$n"

printf '{"event":"model","at":1001,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
echo 'withdraw 20 [1]' > answer
n=$(submit answer)
await judged "$n"

printf '{"event":"model","at":1002,"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
printf '{"event":"tool","at":1003,"command":"true","exit":0}\n' >> "$session/journal.jsonl"
echo 15 > answer
n=$(submit answer)
await judged "$n"
exit 1
"#])
    .starting_record("10\n")
    .with("minutes", json!(5.0))
    .with("context_window_tokens", json!(10_000_000))
    .with("budget_dollars", json!(20.0))
    .with("stall_dollars", json!(1.5))
    .with(
        "prices",
        json!({ "input": 1.0, "cached_input": 0.5, "output": 2.0 }),
    );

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
            "scope": "swarm",
            "check_every_turns": 25,
            "sandbox": "none",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));

    swarm.ended("agents_ended");
    let records: Vec<u64> = swarm
        .events_named("record")
        .iter()
        .map(|ev| ev["number"].as_u64().expect("record number"))
        .collect();
    assert_eq!(records, [0, 1, 0]);

    let _ = std::fs::remove_file(swarm.run.join("ref_input.json"));
    std::fs::write(swarm.root.join("part2"), "").expect("mark part 2");
    swarm.continued("agents_ended");
    let ref_input: Value =
        serde_json::from_str(&read(&swarm.run.join("ref_input.json"))).expect("parse ref_input");
    let dollars_since_move = ref_input["dollars_since_last_move"]
        .as_f64()
        .expect("dollars_since_last_move");
    assert!(
        (dollars_since_move - 1.0).abs() < 1e-6,
        "continue must preserve spend_at_last_move from revert to baseline #0 ($2.00 -> $1.00 delta), got {dollars_since_move}"
    );
}

#[test]
fn record_baton_unicode_folded_reserved_names_and_case_or_nfd_winning_replacement() {
    let judge_cmd = r#"python3 - <<'PY'
import json, os, sys
entries = sorted(f for f in os.listdir(".") if os.path.isfile(f))
val = float(open(entries[0]).read().strip())
if val < 0:
    print(json.dumps({"status": "invalid", "feedback": "negative value"}))
else:
    print(json.dumps({"status": "valid", "score": val, "feedback": f"files={entries}"}))
PY"#;

    let agent_script = r#"
python3 - <<'PY'
import json, os, subprocess, time

run = os.environ["SMENOS_RUN"]
rec_name = "record.j\u017fon"
rej_name = "rejected.j\u017fon"
open(rec_name, "w").write("1\n")
open(rej_name, "w").write("1\n")

for bad in [rec_name, rej_name]:
    res = subprocess.run(["submit", bad], capture_output=True, text=True)
    assert res.returncode != 0, f"submit accepted {bad!r}: {res.stdout}"
    assert "is reserved for" in res.stderr, f"unexpected stderr for {bad!r}: {res.stderr}"

for idx, bad in enumerate([rec_name, rej_name]):
    base = os.path.join(run, "submit", "1", f"tampered-fold-{idx}")
    tmp = base + ".tmp"
    os.makedirs(tmp, exist_ok=True)
    open(os.path.join(tmp, "request.json"), "w").write(json.dumps({"files": [bad]}))
    open(os.path.join(tmp, "att." + bad), "w").write("1\n")
    os.rename(tmp, base)
    reply_path = base + ".reply"
    while not os.path.isfile(reply_path):
        pass
    reply = json.load(open(reply_path))
    assert reply.get("status") == "error", f"tampered {bad!r} accepted: {reply}"
    assert "is reserved for" in reply.get("error", ""), f"unexpected reply for {bad!r}: {reply}"
PY

echo -1 > bad_sub
nbad=$(submit bad_sub)
await judged "$nbad"

echo 10 > Answer
n1=$(submit Answer)
await judged "$n1"

rm -f Answer
echo 5 > answer
n2=$(submit answer)
await judged "$n2"

rm -f answer
python3 - <<'PY'
import subprocess
nfc = "caf\u00e9"
open(nfc, "w").write("4\n")
out = subprocess.check_output(["submit", nfc], text=True).strip()
open("n3_id", "w").write(out + "\n")
PY
await judged "$(cat n3_id)"

python3 - <<'PY'
import os, subprocess
for f in list(os.listdir(".")):
    if f.startswith("caf"):
        os.remove(f)
nfd = "cafe\u0301"
open(nfd, "w").write("2\n")
out = subprocess.check_output(["submit", nfd], text=True).strip()
open("n4_id", "w").write(out + "\n")
PY
await judged "$(cat n4_id)"
touch agent_done
exit 1
"#;

    let swarm = Swarm::new(&[agent_script])
        .with("sandbox", json!(HOST_SANDBOX))
        .with("baton", json!("observe"))
        .manifest_json(json!({
            "objective": { "kind": "single-direction", "direction": "lower" },
            "judge": {
                "sandbox": HOST_SANDBOX,
                "command": judge_cmd,
                "time_limit_seconds": 30,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            },
        }));

    swarm.ended("agents_ended");
    assert!(
        swarm.work(1, "agent_done").is_file(),
        "agent failed early; stderr:\n{}",
        read(&swarm.run.join("agents/1/output"))
    );

    let rec_dir = swarm.run.join("record");
    let rec_meta = read_json(&rec_dir.join("record.json"));
    assert_eq!(rec_meta["measure"], 2.0, "{rec_meta}");
    let rej_meta: Value =
        serde_json::from_str(&read(&rec_dir.join("rejected.json"))).expect("parse rejected.json");
    let rej_arr = rej_meta.as_array().expect("rejected array");
    assert_eq!(rej_arr.len(), 1, "{rej_meta}");

    let non_meta_files: Vec<PathBuf> = std::fs::read_dir(&rec_dir)
        .expect("read record dir")
        .map(|e| e.expect("dir entry").path())
        .filter(|p| {
            let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            n != "record.json" && n != "rejected.json"
        })
        .collect();
    assert_eq!(
        non_meta_files.len(),
        1,
        "winning file must survive case and NFC->NFD replacement in record/: {non_meta_files:?}"
    );
    assert_eq!(read(&non_meta_files[0]), "2\n");

    let r_case = swarm.result("1", 3);
    assert_eq!(r_case["verdict"], "valid", "{r_case}");
    assert_eq!(r_case["measure"], 5.0, "{r_case}");
}
