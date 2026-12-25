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
    let swarm = Swarm::new(&["exit 1"]).starting_record("gate\n");
    let child = swarm.spawn();
    wait_for("the starting record's judge", || {
        swarm.run.join("results/package/0/answer").exists()
    });
    assert!(!swarm.run.join("agents").exists());
    assert!(!swarm.run.join("journal.jsonl").exists());
    std::fs::write(swarm.package.join("open"), "").expect("open the gate");
    finished(child);
    assert_eq!(swarm.end()["reason"], "agents_ended");
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    assert!(!task.contains("UTC"), "{task}");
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
fn a_malformed_verdict_a_judge_timeout_and_a_failing_judge_are_invalid_with_a_reason() {
    let swarm = Swarm::new(&[r#"
for answer in garbage slow fail 6; do echo "$answer" > answer; n=$(submit answer); await judged "$n"; done
exit 1"#])
    .judge_time_limit(1);
    swarm.ended("agents_ended");
    let malformed = swarm.result("1", 1);
    assert!(
        fault_notes(&malformed, "invalid_output")
            .starts_with("the judge's last line is not a valid JudgeOutput JSON line such as"),
        "{malformed}"
    );
    assert!(
        fault_notes(&malformed, "invalid_output").ends_with(": nonsense"),
        "{malformed}"
    );
    assert_eq!(
        fault_notes(&swarm.result("1", 2), "judge_timeout"),
        "the judge ran past its time limit of 1 s (judge.time_limit_seconds in manifest.json)"
    );
    assert_eq!(
        fault_notes(&swarm.result("1", 3), "judge_error"),
        "the judge exited with status 7: broken"
    );
    assert_eq!(swarm.result("1", 4), valid(4, json!(1), 6.0));
    assert_eq!(read(&swarm.run.join("record/answer")), "6\n");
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
fn valid_withdrawal_supersedes_starting_record_while_invalid_withdrawal_is_judge_error() {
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
cp "$SMENOS_RUN/record/record.json" seen_record.json
touch $ROOT/two-heard
exit 1"#,
    ])
    .starting_record("9\n");
    let child = swarm.spawn();
    wait_for("invalid refute settled as judge_error", || {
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
fn a_wrong_withdraws_list_makes_the_judgment_invalid_and_withdraws_nothing() {
    let swarm = Swarm::new(&[r#"
for answer in 5 bad "withdraw 1 [9]" "withdraw 1 [4]" "withdraw 1 [2]" "withdraw 1 [1,1]" \
    "withdraw 1 [1.5]" "withdraw 1 7" "refute [1]" "withdraw 8 [1]" "withdraw 9 [1]"; do
    echo "$answer" > answer; n=$(submit answer); await judged "$n"
done
exit 1"#]);
    swarm.ended("agents_ended");
    for (number, why) in [
        (3, "there is no result 9"),
        (4, "4 is the submission being judged"),
        (5, "result 2 is invalid"),
        (6, "it names 1 twice"),
        (11, "result 1 was already withdrawn by submission 10"),
    ] {
        assert_eq!(
            fault_notes(&swarm.result("1", number), "invalid_withdrawal"),
            format!(
                "the judge's `withdraws` is wrong: {why}; it lists the numbers of earlier results that are valid, each once"
            )
        );
    }
    for number in [7, 8, 9] {
        let notes = fault_notes(&swarm.result("1", number), "invalid_output");
        assert!(!notes.is_empty(), "{notes}");
    }
    assert!(
        fault_notes(&swarm.result("1", 9), "invalid_output").contains("withdraws"),
        "{}",
        swarm.result("1", 9)
    );
    assert_eq!(
        swarm.result("1", 10),
        valid_withdrawing(10, json!(1), 8.0, &[1])
    );
    assert_eq!(swarm.result("1", 1), withdrawn(1, json!(1), 5.0, 10));
    let withdrawn_by: Vec<u64> = swarm
        .events_named("withdrawn")
        .iter()
        .map(|event| event["withdrawn_by"].as_u64().expect("a number"))
        .collect();
    assert_eq!(withdrawn_by, [10]);
    let events: Vec<Value> = swarm.events();
    let position = |name: &str, number: u64| {
        events
            .iter()
            .position(|event| event["event"] == name && event["number"] == number)
            .expect("the event")
    };
    assert_eq!(swarm.events_named("record").len(), 2);
    assert!(position("result", 9) < position("withdrawn", 1));
    assert!(swarm.events_named("record_none").is_empty());
    assert_eq!(read(&swarm.run.join("record/answer")), "withdraw 8 [1]\n");
}

#[test]
fn a_starting_record_that_withdraws_refuses_the_run() {
    let swarm = Swarm::new(&["exit 1"]).starting_record("withdraw 9 [0]\n");
    let error = swarm.refused();
    assert!(
        error.contains(
            "the judge faulted on the package's baseline (the judge's `withdraws` is wrong: 0 is the submission being judged; it lists"
        ),
        "{error}"
    );
    assert!(!swarm.run.join("journal.jsonl").exists());
}

#[test]
fn submit_returns_the_number_at_once_and_delivers_the_verdict_to_the_inbox() {
    let swarm = Swarm::new(&[r#"
echo gate > answer
submit answer > submitted
touch returned
verdict() { ls "$session"/inbox/*-result-1.md; }
await verdict
cat "$session"/inbox/*-result-1.md > inbox_verdict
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
fn an_invalid_submission_verdict_arrives_in_the_submitting_agents_inbox() {
    let swarm = Swarm::new(&[r#"
echo bad > answer
submit answer > submitted
verdict() { ls "$session"/inbox/*-result-1.md; }
await verdict
cat "$session"/inbox/*-result-1.md > inbox_verdict
exit 1"#]);
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "submitted")), "1\n");
    assert_eq!(
        read(&swarm.work(1, "inbox_verdict")),
        "Submission 1 is invalid. Feedback: \"bad answer\"\n"
    );
}

#[test]
fn a_valid_non_record_submission_verdict_arrives_without_record_in_the_inbox() {
    let swarm = Swarm::new(&[r#"
echo 5 > answer
submit answer > /dev/null
verdict1() { ls "$session"/inbox/*-result-1.md; }
await verdict1
cat "$session"/inbox/*-result-1.md > first
echo 7 > answer
submit answer > /dev/null
verdict2() { ls "$session"/inbox/*-result-2.md; }
await verdict2
cat "$session"/inbox/*-result-2.md > second
exit 1"#]);
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "first")),
        "Submission 1 is valid (record): measure 5. Feedback: \"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(1, "second")),
        "Submission 2 is valid: measure 7. Feedback: \"ok\"\n"
    );
}

#[test]
fn a_withdrawn_results_author_is_notified_in_its_inbox() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer
submit answer > /dev/null
await judged 1
touch $ROOT/one-judged
notice() { ls "$session"/inbox/*-withdrawn-1.md; }
await notice
cat "$session"/inbox/*-withdrawn-1.md > withdrawn_notice
exit 1"#,
        r#"
await test -e $ROOT/one-judged
echo "withdraw 7 [1]" > answer
submit answer > /dev/null
verdict() { ls "$session"/inbox/*-result-1.md; }
await verdict
cat "$session"/inbox/*-result-1.md > verdict
exit 1"#,
    ]);
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "withdrawn_notice")),
        "Submission 1 was withdrawn.\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict")),
        "Submission 1 is valid (record): measure 7. Feedback: \"ok\"\n"
    );
    let two_inbox = inbox_names(&swarm, 2);
    assert!(
        two_inbox.iter().all(|name| !name.contains("withdrawn")),
        "{two_inbox:?}"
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
fn sharing_none_hides_the_results_and_the_record_of_others() {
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
    .with("baton", json!("blind"));
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tfeedback\n1\tvalid\t5\trecord\t\"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "listing")),
        "number\tverdict\tmeasure\trecord\tfeedback\n1\tvalid\t4\trecord\t\"ok\"\n"
    );
    assert!(!swarm.run.join("shared").exists());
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
fn sharing_none_verdict_inbox_does_not_leak_another_agents_better_record() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer; submit answer > /dev/null
verdict1() { ls "$session"/inbox/*-result-1.md; }
await verdict1
cat "$session"/inbox/*-result-1.md > verdict1
touch $ROOT/one-judged
exit 1"#,
        r#"
await test -e $ROOT/one-judged
echo 10 > answer; submit answer > /dev/null
verdict1() { ls "$session"/inbox/*-result-1.md; }
await verdict1
cat "$session"/inbox/*-result-1.md > verdict1
echo 7 > answer; submit answer > /dev/null
verdict2() { ls "$session"/inbox/*-result-2.md; }
await verdict2
cat "$session"/inbox/*-result-2.md > verdict2
exit 1"#,
    ])
    .starting_record("8\n")
    .with("baton", json!("blind"));
    swarm.ended("agents_ended");
    assert_eq!(
        read(&swarm.work(1, "verdict1")),
        "Submission 1 is valid: measure 5. Feedback: \"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict1")),
        "Submission 1 is valid: measure 10. Feedback: \"ok\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict2")),
        "Submission 2 is valid: measure 7. Feedback: \"ok\"\n"
    );
    assert_eq!(read(&swarm.run.join("record/answer")), "5\n");
}

#[test]
fn record_news_arrives_in_the_other_inboxes() {
    let swarm = Swarm::new(&[
        r#"
echo 5 > answer; submit answer
await test -e $ROOT/two-heard
exit 1"#,
        r#"
await test -e "$SMENOS_RUN/record/record.json"
cp "$SMENOS_RUN/record/record.json" seen_record.json
cat "$SMENOS_RUN/record/answer" > seen
results > listing
touch $ROOT/two-heard
exit 1"#,
    ]);
    swarm.ended("agents_ended");
    let seen_record: Value =
        serde_json::from_str(&read(&swarm.work(2, "seen_record.json"))).expect("record.json");
    assert_eq!(seen_record, json!({"id": 1, "measure": 5.0}));
    assert_eq!(read(&swarm.work(2, "seen")), "5\n");
    assert_eq!(
        read(&swarm.work(2, "listing")),
        "number\tverdict\tmeasure\trecord\tfeedback\n"
    );
    assert!(!swarm.run.join("shared").exists());
    assert!(inbox_names(&swarm, 2).is_empty());
    let one_inbox = inbox_names(&swarm, 1);
    assert_eq!(one_inbox.len(), 1, "{one_inbox:?}");
    assert!(one_inbox[0].ends_with("-result-1.md"), "{one_inbox:?}");
    assert_eq!(read(&swarm.run.join("agents/1/prompt.md")), BUILTIN_PROMPT);
    assert_eq!(
        read(&swarm.run.join("agents/1/task.md")),
        format!(
            "Find the smallest number.\n\n## Facts\n\n\
             - The problem package is in {}.\n\
             - Commands start in {}. Keep your files there.\n\
             - `submit <file>...` sends files to the judge as one submission, prints its number and returns at once (if you already have an unstarted queued submission, it is automatically retracted and replaced); the verdict arrives in your inbox and is listed by `results`.\n\
             - `results` lists your settled submissions from this leg, newest first.\n\
             {}\
             - A reply without a tool call ends your work: no message tells you to continue.\n\
             - Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it.\n\
             - The current record metadata (record.json), rejection log (rejected.json), and winning files are read-only in {} ($SMENOS_BATON).\n\
             - The machine has {} CPUs.\n",
            swarm.package.display(),
            swarm.run.join("agents/1/work").display(),
            END_FACT,
            swarm.run.join("record").display(),
            cpus()
        )
    );
    let config: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/config.json"))).expect("a config");
    assert_eq!(
        config,
        json!({
            "model": "model-under-test",
            "reasoning_effort": "high",
            "workdir": "work",
            "auth_file": swarm.root.join("smenos-config/accounts/openai/auth.json"),
            "api_base": "https://model.invalid",
            "bash_timeout_seconds": 60,
            "bash_timeout_seconds_max": 300,
            "bash_output_bytes_max": 40000,
            "context_window_tokens": 272000,
            "model_call_seconds_max": 900,
            "retries": 3,
            "retry_wait_seconds": 10,
            "refusals_max": 3,
        })
    );
}

#[test]
fn a_wrong_configuration_is_refused_with_what_to_do() {
    for (key, value, expected) in [
        ("record_news", json!(true), "unknown field `record_news`"),
        ("sharing", json!("ledger"), "unknown field `sharing`"),
        ("roles", json!([]), "unknown field `roles`"),
        (
            "operating_principle",
            json!("principle.md"),
            "unknown field `operating_principle`",
        ),
        (
            "agent_prompt",
            json!("prompt.md"),
            "unknown field `agent_prompt`",
        ),
        (
            "auth_file",
            json!("/tmp/auth.json"),
            "unknown field `auth_file`",
        ),
        (
            "auth_base",
            json!("https://auth.openai.com"),
            "unknown field `auth_base`",
        ),
        ("restarts_max", json!(2), "unknown field `restarts_max`"),
        (
            "restart_window_minutes",
            json!(60),
            "unknown field `restart_window_minutes`",
        ),
        (
            "continue_minutes_min",
            json!(2),
            "unknown field `continue_minutes_min`",
        ),
        (
            "continue_wait_seconds",
            json!(10),
            "unknown field `continue_wait_seconds`",
        ),
        (
            "continue_message",
            json!("go"),
            "unknown field `continue_message`",
        ),
        (
            "end_warning_minutes",
            json!(1),
            "unknown field `end_warning_minutes`",
        ),
        (
            "bash_timeout_seconds_max",
            json!(300),
            "unknown field `bash_timeout_seconds_max`",
        ),
        (
            "bash_output_bytes_max",
            json!(40000),
            "unknown field `bash_output_bytes_max`",
        ),
        (
            "model_call_seconds_max",
            json!(900),
            "unknown field `model_call_seconds_max`",
        ),
        ("retries", json!(3), "unknown field `retries`"),
        (
            "retry_wait_seconds",
            json!(10),
            "unknown field `retry_wait_seconds`",
        ),
        ("refusals_max", json!(3), "unknown field `refusals_max`"),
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
            json!([{"name": "scout\tone", "brief": "/tmp/brief.md"}]),
            "whitespace or control",
        ),
        (
            "agents",
            json!([{"name": "scout\none", "brief": "/tmp/brief.md"}]),
            "whitespace or control",
        ),
        (
            "agents",
            json!([{"name": "scout\x1fone", "brief": "/tmp/brief.md"}]),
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
            "agents",
            json!([{"name": "scout", "extra": true}]),
            "unknown field `extra`",
        ),
        (
            "judge_concurrency",
            json!(0),
            "unknown field `judge_concurrency`",
        ),
        (
            "minutes",
            json!(0),
            "minutes is 0; give a number above zero",
        ),
        (
            "sandbox",
            json!("chroot"),
            "unknown variant `chroot`, expected `bwrap` or `none`",
        ),
        ("workdir", json!("elsewhere"), "unknown field `workdir`"),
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
fn each_agent_gets_its_role_in_task_journal_and_status() {
    let swarm = Swarm::new(&["exit 1", "exit 1", "exit 1", "exit 1"]);
    let explorer = swarm.brief("explorer.md", b"\n  Try primes first.\n\n\n");
    let builder = swarm.brief("builder.md", b"Try squares first.\nThen cubes.");
    let explorer_two = swarm.brief("explorer-two.md", b"Try powers of two.\n");
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "explorer", "count": 2, "brief": explorer },
            { "name": "builder", "brief": builder },
            { "name": "explorer", "brief": explorer_two },
        ]),
    );
    swarm.ended_failed("agents_ended");
    for (agent, role, own, other) in [
        (1, "explorer", "Try primes first.", "Try squares first."),
        (2, "explorer", "Try primes first.", "Try powers of two."),
        (
            3,
            "builder",
            "Try squares first.\nThen cubes.",
            "Try primes first.",
        ),
        (4, "explorer", "Try powers of two.", "Try squares first."),
    ] {
        let task = read(&swarm.run.join(format!("agents/{agent}/task.md")));
        assert!(!task.contains("You are agent"), "{task}");
        assert!(!task.contains(&format!("role: {role}")), "{task}");
        assert!(
            task.ends_with(&format!(
                "- The current record metadata (record.json), rejection log (rejected.json), and winning files are read-only in {} ($SMENOS_BATON).\n- The machine has {} CPUs.\n\n## Brief\n\n{own}\n",
                swarm.run.join("record").display(),
                cpus()
            )),
            "{task}"
        );
        assert!(task.contains(END_FACT), "{task}");
        assert!(!task.contains(other), "{task}");
        let config: Value = serde_json::from_str(&read(
            &swarm.run.join(format!("agents/{agent}/config.json")),
        ))
        .expect("agent config");
        assert!(config.get("roles").is_none(), "{config}");
    }
    let starts = swarm.events_named("start");
    assert_eq!(starts.len(), 1);
    assert_eq!(
        starts[0]["names"],
        json!(["explorer", "explorer", "builder", "explorer"])
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\texplorer\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             2\texplorer\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             3\tbuilder\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             4\texplorer\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );
}

#[test]
fn role_counts_that_do_not_sum_to_agents_are_refused_before_any_agent_starts() {
    for (agents_json, expected) in [
        (json!([]), "agents is empty; give at least one agent"),
        (
            json!([{ "name": "scout", "count": 0 }]),
            "agent \"scout\" has count 0; give at least one",
        ),
        (
            json!([{ "name": "scout", "count": u32::MAX }, { "name": "builder", "count": 1 }]),
            "total agent count exceeds maximum supported count",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1", "exit 1"]).with("agents", agents_json);
        let error = swarm.refused();
        assert!(error.contains(expected), "{error}");
        assert!(!swarm.run.join("agents").exists());
        assert!(!swarm.run.join("journal.jsonl").exists());
    }
    let huge_preflight_refusal = Swarm::new(&["exit 1"])
        .with("agents", json!(u32::MAX))
        .with("minutes", json!(0));
    let error = huge_preflight_refusal.refused();
    assert!(error.contains("minutes"), "{error}");
    assert!(!huge_preflight_refusal.run.join("agents").exists());
    assert!(!huge_preflight_refusal.run.join("journal.jsonl").exists());
}

#[test]
fn a_role_brief_that_is_not_readable_text_is_refused() {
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
fn operating_principle_and_agent_prompt_are_removed_and_problem_plus_brief_are_the_two_layers() {
    let swarm = Swarm::new(&["exit 1", "exit 1"]);
    let brief_one = swarm.brief("one.md", b"Try primes first.\n");
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "explorer", "brief": brief_one },
            { "name": "builder" },
        ]),
    );
    swarm.ended_failed("agents_ended");
    let task_one = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task_one.ends_with(&format!(
            "- The current record metadata (record.json), rejection log (rejected.json), and winning files are read-only in {} ($SMENOS_BATON).\n- The machine has {} CPUs.\n\n## Brief\n\nTry primes first.\n",
            swarm.run.join("record").display(),
            cpus()
        )),
        "{task_one}"
    );
    assert!(!task_one.contains("## Operating principle"), "{task_one}");
    let task_two = read(&swarm.run.join("agents/2/task.md"));
    assert!(!task_two.contains("## Brief"), "{task_two}");
    assert_eq!(read(&swarm.run.join("agents/1/prompt.md")), BUILTIN_PROMPT);
}
