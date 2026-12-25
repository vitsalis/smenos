use super::*;

#[test]
fn judge_json_rejects_invalid_objective_configurations() {
    for (judge, expected) in [
        (
            json!({
                "command": FRONTIER_JUDGE,
                "direction": "lower",
                "metrics": { "gap": "lower" },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `direction`",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "missing field `objective`",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": {} },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "objective.metrics is empty; give at least one metric",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "empty name",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "-": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "\"-\" is reserved",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap extra": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "whitespace",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap\tx": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "whitespace",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap\nx": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "whitespace",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap\x1fx": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "control",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap=1": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "'='",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap,work": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "','",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "pareto-frontier", "metrics": { "gap": "lower" } },
                "extra": true,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `extra`",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).judge_json(judge);
        let error = swarm.refused();
        assert!(error.contains(expected), "{error}");
        assert!(!swarm.run.join("journal.jsonl").exists());
    }
}

#[test]
fn judge_stdout_validation_rejects_mismatched_or_malformed_metrics_and_measure() {
    let swarm = Swarm::new(&[r#"
for line in \
    '{"valid":true,"measure":5,"notes":"ok"}' \
    '{"valid":true,"measure":5,"metrics":{"gap":1,"work":2},"notes":"ok"}' \
    '{"valid":true,"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1,"work":2,"extra":3},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1,"extra":3},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1e309,"work":2},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":NaN,"work":2},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1,"work":null},"notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1,"work":2},"notes":"good"}'
do
    printf '%s\n' "$line" > answer
    n=$(submit answer)
    await judged "$n"
done
exit 1"#])
    .judge_metrics(json!({ "gap": "lower", "work": "higher" }));
    swarm.ended("agents_ended");
    assert!(
        invalid_notes(&swarm.result("1", 1))
            .contains("this package uses metrics, not measure; omit measure and print metrics")
    );
    assert!(
        invalid_notes(&swarm.result("1", 2))
            .contains("this package uses metrics, not measure; omit measure and print metrics")
    );
    assert!(invalid_notes(&swarm.result("1", 3)).contains("without metrics"));
    let r4 = swarm.result("1", 4);
    let missing = invalid_notes(&r4);
    assert!(missing.contains("work"), "{missing}");
    let r5 = swarm.result("1", 5);
    let unknown = invalid_notes(&r5);
    assert!(unknown.contains("extra"), "{unknown}");
    let r6 = swarm.result("1", 6);
    let both = invalid_notes(&r6);
    assert!(both.contains("work") && both.contains("extra"), "{both}");
    for number in [7, 8, 9] {
        let result = swarm.result("1", number);
        assert_eq!(result["verdict"], "invalid", "{result}");
        assert!(result.get("metrics").is_none(), "{result}");
        assert!(result.get("measure").is_none(), "{result}");
    }
    assert_eq!(
        swarm.result("1", 10),
        valid_metrics(10, json!(1), json!({ "gap": 1.0, "work": 2.0 }), "good")
    );

    let single = Swarm::new(&[r#"
for line in \
    '{"valid":true,"metrics":{"gap":1},"notes":"ok"}' \
    '{"valid":true,"measure":5,"metrics":{"gap":1},"notes":"ok"}' \
    '{"valid":true,"measure":5,"notes":"ok"}'
do
    printf '%s\n' "$line" > answer
    n=$(submit answer)
    await judged "$n"
done
exit 1"#])
    .judge_json(json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "single-direction",
            "direction": "lower",
        },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }));
    single.ended("agents_ended");
    assert!(
        invalid_notes(&single.result("1", 1)).contains("this package uses measure, not metrics")
    );
    assert!(
        invalid_notes(&single.result("1", 2)).contains("this package uses measure, not metrics")
    );
    assert_eq!(single.result("1", 3), valid(3, json!(1), 5.0));
}

#[test]
fn frontier_pareto_dominance_ties_results_status_journal_and_news() {
    let swarm = Swarm::new(&[
        r#"
printf '%s\n' '{"valid":true,"metrics":{"work":90,"gap":4,"ct_excess":0},"notes":"s1"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict1
touch $ROOT/s1-done
await test -e $ROOT/s4-done
cp "$SMENOS_RUN/frontier/frontier.json" frontier_after_s4.json
printf '%s\n' '{"valid":true,"metrics":{"work":85.25,"gap":8.5,"ct_excess":0},"notes":"s5"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict5
printf '%s\n' '{"valid":false,"notes":"broken"}' > answer
submit answer > /dev/null
await judged 3
printf '%s\n' '{"valid":true,"metrics":{"work":82,"gap":7,"ct_excess":0},"notes":"s7"}' > answer
submit answer > /dev/null
await judged 4
results > listing
touch $ROOT/one-done
exit 1"#,
        r#"
await test -e $ROOT/s1-done
cp "$SMENOS_RUN/frontier/frontier.json" frontier_after_s1.json
printf '%s\n' '{"valid":true,"metrics":{"work":95,"gap":4,"ct_excess":2},"notes":"s2"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict2
printf '%s\n' '{"valid":true,"metrics":{"work":90,"gap":4,"ct_excess":0},"notes":"s3"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict3
printf '%s\n' '{"valid":true,"metrics":{"work":80,"gap":6,"ct_excess":0},"notes":"s4"}' > answer
submit answer > /dev/null
v3() { ls "$session"/inbox/*-result-3.md; }
await v3
cat "$session"/inbox/*-result-3.md > verdict4
touch $ROOT/s4-done
await test -e $ROOT/one-done
cp "$SMENOS_RUN/frontier/frontier.json" frontier_final.json
exit 1"#,
    ])
    .judge_metrics(json!({
        "work": "lower",
        "gap": "higher",
        "ct_excess": "lower",
    }))
    .starting_record(r#"{"valid":true,"metrics":{"work":100,"gap":5,"ct_excess":1},"notes":"base"}"#);
    swarm.ended("agents_ended");
    assert!(!swarm.run.join("record").exists());
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.contains(&format!(
            "- The current non-dominated frontier metadata (frontier.json) and entry directories (<id>/) are read-only in {}.\n",
            swarm.run.join("frontier").display()
        )),
        "{task}"
    );
    assert!(!task.contains("shared"), "{task}");
    assert!(!task.contains("record.json"), "{task}");
    assert_eq!(
        swarm.result("package", 0),
        valid_metrics(
            0,
            Value::Null,
            json!({ "ct_excess": 1.0, "gap": 5.0, "work": 100.0 }),
            "base"
        )
    );
    assert_eq!(
        swarm.result("1", 5),
        valid_metrics_leg(
            5,
            json!(1),
            json!(1),
            json!(2),
            json!({ "ct_excess": 0.0, "gap": 8.5, "work": 85.25 }),
            "s5"
        )
    );
    assert!(swarm.result("1", 5).get("measure").is_none());
    assert!(swarm.events_named("record").is_empty());
    assert!(swarm.events_named("record_none").is_empty());
    let frontiers: Vec<Value> = swarm
        .events_named("frontier")
        .into_iter()
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(
        frontiers,
        [
            json!([0]),
            json!([0, 1]),
            json!([4]),
            json!([4, 5]),
            json!([4, 5, 7])
        ]
    );
    assert_eq!(
        read(&swarm.work(1, "verdict1")),
        "Submission 1 is valid (frontier): ct_excess=0 gap=4 work=90. Notes: \"s1\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict2")),
        "Submission 1 is valid: ct_excess=2 gap=4 work=95. Notes: \"s2\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict3")),
        "Submission 2 is valid: ct_excess=0 gap=4 work=90. Notes: \"s3\"\n"
    );
    assert_eq!(
        read(&swarm.work(2, "verdict4")),
        "Submission 3 is valid (frontier): ct_excess=0 gap=6 work=80. Notes: \"s4\"\n"
    );
    assert_eq!(
        read(&swarm.work(1, "verdict5")),
        "Submission 2 is valid (frontier): ct_excess=0 gap=8.5 work=85.25. Notes: \"s5\"\n"
    );
    let after_s1: Value =
        serde_json::from_str(&read(&swarm.work(2, "frontier_after_s1.json"))).expect("after s1");
    assert_eq!(
        after_s1,
        json!([
            { "id": 0, "metrics": { "ct_excess": 1.0, "gap": 5.0, "work": 100.0 } },
            { "id": 1, "metrics": { "ct_excess": 0.0, "gap": 4.0, "work": 90.0 } },
        ])
    );
    let after_s4: Value =
        serde_json::from_str(&read(&swarm.work(1, "frontier_after_s4.json"))).expect("after s4");
    assert_eq!(
        after_s4,
        json!([
            { "id": 4, "metrics": { "ct_excess": 0.0, "gap": 6.0, "work": 80.0 } },
        ])
    );
    let final_frontier: Value =
        serde_json::from_str(&read(&swarm.work(2, "frontier_final.json"))).expect("final frontier");
    assert_eq!(
        final_frontier,
        json!([
            { "id": 4, "metrics": { "ct_excess": 0.0, "gap": 6.0, "work": 80.0 } },
            { "id": 5, "metrics": { "ct_excess": 0.0, "gap": 8.5, "work": 85.25 } },
            { "id": 7, "metrics": { "ct_excess": 0.0, "gap": 7.0, "work": 82.0 } },
        ])
    );
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n\
         4\tvalid\tct_excess=0 gap=7 work=82\tfrontier\t\"s7\"\n\
         3\tinvalid (rejected)\t-\t-\t\"broken\"\n\
         2\tvalid\tct_excess=0 gap=8.5 work=85.25\tfrontier\t\"s5\"\n\
         1\tvalid\tct_excess=0 gap=4 work=90\t-\t\"s1\"\n"
    );
    let status = swarm.status();
    assert!(!status.contains("\nrecord\t"), "{status}");
    assert!(
        status.contains(
            "\nsubmissions\t7\n\
             frontier\tresult 4, agent 2, ct_excess=0 gap=6 work=80\n\
             frontier\tresult 5, agent 1, ct_excess=0 gap=8.5 work=85.25\n\
             frontier\tresult 7, agent 1, ct_excess=0 gap=7 work=82\n"
        ),
        "{status}"
    );
    assert!(
        status.ends_with(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tfrontier\tidle\toutput\n\
             1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t4\t3\t2\t-\tnone\n\
             2\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t3\t3\t1\t-\tnone\n"
        ),
        "{status}"
    );
}

#[test]
fn frontier_out_of_order_tied_judgments_keep_the_lower_submission_number() {
    let swarm = Swarm::new(&[
        r#"
printf '%s\n' 'hold a {"valid":true,"metrics":{"a":1,"b":10},"notes":"ok"}' > answer
submit answer > sub1
await test -e $ROOT/done
results > listing
exit 1"#,
        r#"
await test -e "$PACKAGE/started-a"
printf '%s\n' '{"valid":true,"metrics":{"a":1,"b":10},"notes":"ok"}' > answer
submit answer > sub2
touch $ROOT/sub2-done
exit 1"#,
    ])
    .judge_metrics(json!({ "a": "lower", "b": "higher" }))
    .with("judge_concurrency", json!(2));
    let child = swarm.spawn();
    wait_for("submission 2 to finish first and hold the frontier", || {
        swarm.root.join("sub2-done").exists() && swarm.events_named("frontier").len() == 1
    });
    assert_eq!(swarm.events_named("frontier")[0]["numbers"], json!([2]));
    std::fs::write(swarm.package.join("open-a"), "").expect("open gate a");
    wait_for(
        "submission 1 to finish and take the frontier on tie",
        || swarm.run.join("results/1/1.json").exists() && swarm.events_named("frontier").len() == 2,
    );
    std::fs::write(swarm.root.join("done"), "").expect("release agent 1");
    finished(child);
    assert_eq!(swarm.end()["reason"], "agents_ended");
    let frontiers: Vec<Value> = swarm
        .events_named("frontier")
        .into_iter()
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(frontiers, [json!([2]), json!([1])]);
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n\
         1\tvalid\ta=1 b=10\tfrontier\t\"ok\"\n"
    );
    let status = swarm.status();
    assert!(
        status.contains("\nfrontier\tresult 1, agent 1, a=1 b=10\n"),
        "{status}"
    );
    assert!(!status.contains("result 2"), "{status}");
}

#[test]
fn frontier_sharing_none_isolates_verdicts_and_results_and_bwrap_omits_record() {
    let isolated = Swarm::new(&[
        r#"
printf '%s\n' '{"valid":true,"metrics":{"a":1,"b":100},"notes":"best"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict1
exit 1"#,
        r#"
await test -e one-judged
ls "$SMENOS_RUN" > seen_iso
printf '%s\n' '{"valid":true,"metrics":{"a":5,"b":20},"notes":"own-good"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict2
printf '%s\n' '{"valid":true,"metrics":{"a":6,"b":15},"notes":"own-worse"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict3
results > listing
exit 1"#,
    ])
    .judge_metrics(json!({ "a": "lower", "b": "higher" }))
    .starting_record(r#"{"valid":true,"metrics":{"a":10,"b":10},"notes":"base"}"#)
    .with("isolated", json!(true))
    .with("sandbox", json!("bwrap"));
    let child = isolated.spawn();
    wait_for("agent 1 submission to be judged", || {
        isolated.run.join("results/1/1.json").exists() && isolated.work(2, ".").exists()
    });
    std::fs::write(isolated.work(2, "one-judged"), "").expect("release agent 2");
    finished(child);
    assert_eq!(isolated.end()["reason"], "agents_ended");
    assert!(!isolated.run.join("record").exists());
    assert_eq!(read(&isolated.work(2, "seen_iso")), "agents\nbin\nsubmit\n");
    assert_eq!(
        read(&isolated.work(1, "verdict1")),
        "Submission 1 is valid (frontier): a=1 b=100. Notes: \"best\"\n"
    );
    assert_eq!(
        read(&isolated.work(2, "verdict2")),
        "Submission 1 is valid (frontier): a=5 b=20. Notes: \"own-good\"\n"
    );
    assert_eq!(
        read(&isolated.work(2, "verdict3")),
        "Submission 2 is valid: a=6 b=15. Notes: \"own-worse\"\n"
    );
    assert_eq!(
        read(&isolated.work(2, "listing")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n\
         2\tvalid\ta=6 b=15\t-\t\"own-worse\"\n\
         1\tvalid\ta=5 b=20\tfrontier\t\"own-good\"\n"
    );
    let status = isolated.status();
    assert!(
        status.contains("\nfrontier\tresult 1, agent 1, a=1 b=100\n"),
        "{status}"
    );
    assert!(
        status.ends_with(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tfrontier\tidle\toutput\n\
             1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t1\t1\t1\t-\tnone\n\
             2\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t2\t2\t-\t-\tnone\n"
        ),
        "{status}"
    );

    let folder = Swarm::new(&[r#"
ls "$SMENOS_RUN" > seen
exit 1"#])
    .judge_metrics(json!({ "a": "lower" }))
    .with("sandbox", json!("bwrap"));
    folder.ended_failed("agents_ended");
    assert!(!folder.run.join("record").exists());
    assert_eq!(
        read(&folder.work(1, "seen")),
        "agents\nbin\nfrontier\nsubmit\n"
    );
}

#[test]
fn frontier_withdrawals_and_continue_restore_frontier_cleanly() {
    let swarm = Swarm::new(&[
        r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    printf '%s\n' '{"valid":true,"metrics":{"a":2,"b":5},"notes":"s1"}' > answer
    n=$(submit answer); await judged "$n"
    printf '%s\n' '{"valid":true,"metrics":{"a":1,"b":10},"notes":"s2"}' > answer
    n=$(submit answer); await judged "$n"
    touch $ROOT/p1-submitted
    w2() { ls "$session"/inbox/*-withdrawn-2.md; }
    await w2
    cat "$session"/inbox/*-withdrawn-2.md > withdrawn2
    results > listing_p1
    ;;
2)
    ;;
3)
    await test -e $ROOT/p3-go
    cp "$SMENOS_RUN/frontier/frontier.json" one_mid_frontier.json
    ls "$SMENOS_RUN/frontier" | sort > one_mid_entries
    printf '%s\n' '{"valid":true,"metrics":{"a":3,"b":4},"notes":"s6"}' > answer
    n=$(submit answer); await judged "$n"
    touch $ROOT/p3-s6
    ;;
esac
exit 1"#,
        r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    await test -e $ROOT/p1-submitted
    printf '%s\n' '{"valid":true,"metrics":{"a":10,"b":1},"notes":"supersedes 2","withdraws":[2]}' > answer
    n=$(submit answer); await judged "$n"
    ;;
2)
    ;;
3)
    printf '%s\n' '{"valid":true,"metrics":{"a":5,"b":2},"notes":"supersedes 1","withdraws":[1]}' > answer
    n=$(submit answer); await judged "$n"
    printf '%s\n' '{"valid":false,"notes":"still bad"}' > answer
    n=$(submit answer); await judged "$n"
    touch $ROOT/p3-after-w1
    await test -e $ROOT/p3-s6
    cp "$SMENOS_RUN/frontier/frontier.json" two_final_frontier.json
    ls "$SMENOS_RUN/frontier" | sort > two_final_entries
    ;;
esac
exit 1"#,
    ])
    .judge_metrics(json!({ "a": "lower", "b": "higher" }));
    swarm.ended("agents_ended");
    assert_eq!(
        swarm.result("1", 2),
        withdrawn_metrics(2, json!(1), json!({ "a": 1.0, "b": 10.0 }), "s2", 3)
    );
    assert_eq!(
        read(&swarm.work(1, "withdrawn2")),
        "Submission 2 was withdrawn.\n"
    );
    assert_eq!(
        read(&swarm.work(1, "listing_p1")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n\
         2\twithdrawn\ta=1 b=10\t-\t\"s2\"\n\
         1\tvalid\ta=2 b=5\tfrontier\t\"s1\"\n"
    );
    let p1_frontiers: Vec<Value> = swarm
        .events_named("frontier")
        .into_iter()
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(p1_frontiers, [json!([1]), json!([2]), json!([1])]);
    let status_p1 = swarm.status();
    assert!(
        status_p1.contains("\nfrontier\tresult 1, agent 1, a=2 b=5\n"),
        "{status_p1}"
    );
    assert!(
        status_p1.ends_with(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tfrontier\tidle\toutput\n\
             1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t2\t1\t1\t-\tnone\n\
             2\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t1\t1\t-\t-\tnone\n"
        ),
        "{status_p1}"
    );

    swarm.continued("agents_ended");
    let p2_frontiers: Vec<Value> = swarm
        .events_named("frontier")
        .into_iter()
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(p2_frontiers, [json!([1]), json!([2]), json!([1])]);

    let child = swarm.start("continue");
    wait_for("frontier updated after withdrawing 1 in part 3", || {
        swarm.root.join("p3-after-w1").exists()
    });
    let status_mid = swarm.status();
    assert!(
        status_mid.contains("\nfrontier\tresult 4, agent 2, a=5 b=2\n"),
        "{status_mid}"
    );
    assert_eq!(swarm.events_named("frontier").len(), 4);
    std::fs::write(swarm.root.join("p3-go"), "").expect("let agent 1 submit s6");
    finished(child);
    assert_eq!(swarm.last_end()["reason"], "agents_ended");
    let p3_frontiers: Vec<Value> = swarm
        .events_named("frontier")
        .into_iter()
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(
        p3_frontiers,
        [json!([1]), json!([2]), json!([1]), json!([4]), json!([6])]
    );
    let mid_frontier: Value =
        serde_json::from_str(&read(&swarm.work(1, "one_mid_frontier.json"))).expect("mid");
    assert_eq!(
        mid_frontier,
        json!([{ "id": 4, "metrics": { "a": 5.0, "b": 2.0 } }])
    );
    assert_eq!(
        read(&swarm.work(1, "one_mid_entries")),
        "4\nfrontier.json\n"
    );
    let final_frontier: Value =
        serde_json::from_str(&read(&swarm.work(2, "two_final_frontier.json"))).expect("final");
    assert_eq!(
        final_frontier,
        json!([{ "id": 6, "metrics": { "a": 3.0, "b": 4.0 } }])
    );
    assert_eq!(
        read(&swarm.work(2, "two_final_entries")),
        "6\nfrontier.json\n"
    );
    let status_p3 = swarm.status();
    assert!(
        status_p3.contains("\nfrontier\tresult 6, agent 1, a=3 b=4\n"),
        "{status_p3}"
    );
    assert!(
        status_p3.ends_with(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tfrontier\tidle\toutput\n\
             1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t3\t$0.00\t3\t1\t1\t-\tnone\n\
             2\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t3\t$0.00\t3\t2\t-\t-\tnone\n"
        ),
        "{status_p3}"
    );
}

#[test]
fn collection_judge_json_and_stdout_validation() {
    for (judge, expected) in [
        (
            json!({
                "command": FRONTIER_JUDGE,
                "collection": false,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `collection`",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "collection": true,
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `collection`",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "catalog", "direction": "lower" },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `direction`",
        ),
        (
            json!({
                "command": FRONTIER_JUDGE,
                "objective": { "kind": "catalog", "metrics": { "gap": "lower" } },
                "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
                "memory_bytes": 67108864,
            }),
            "unknown field `metrics`",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).judge_json(judge);
        let error = swarm.refused();
        assert!(error.contains(expected), "{error}");
        assert!(!swarm.run.join("journal.jsonl").exists());
    }

    let swarm = Swarm::new(&[r#"
for line in \
    '{"valid":true,"measure":5,"dedup_key":"k1","notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1},"dedup_key":"k2","notes":"ok"}' \
    '{"valid":true,"notes":"ok"}' \
    '{"valid":true,"dedup_key":"","notes":"ok"}' \
    '{"valid":true,"dedup_key":"-","notes":"ok"}' \
    '{"valid":true,"dedup_key":"bad key","notes":"ok"}' \
    '{"valid":true,"dedup_key":"bad\tkey","notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"":"high"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"-":"high"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"sev=1":"high"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"severity":"very high"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"severity":"-"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"k","tags":{"severity":"high,crit"},"notes":"ok"}' \
    '{"valid":true,"dedup_key":"auth/jwt-none","notes":"no tags"}' \
    '{"valid":true,"dedup_key":"parser/oob","tags":{"severity":"high","subsystem":"parser"},"notes":"with tags"}'
do
    printf '%s\n' "$line" > answer
    n=$(submit answer)
    await judged "$n"
done
exit 1"#])
    .judge_collection();
    swarm.ended("agents_ended");
    assert!(
        invalid_notes(&swarm.result("1", 1)).contains("catalog"),
        "{}",
        invalid_notes(&swarm.result("1", 1))
    );
    assert!(
        invalid_notes(&swarm.result("1", 2)).contains("catalog"),
        "{}",
        invalid_notes(&swarm.result("1", 2))
    );
    assert!(
        invalid_notes(&swarm.result("1", 3)).contains("dedup_key"),
        "{}",
        invalid_notes(&swarm.result("1", 3))
    );
    for number in 4..=13 {
        let result = swarm.result("1", number);
        assert_eq!(result["verdict"], "invalid", "result {number}: {result}");
        assert!(result.get("dedup_key").is_none(), "{result}");
        assert!(result.get("tags").is_none(), "{result}");
    }
    let r14 = swarm.result("1", 14);
    assert_eq!(r14["verdict"], "valid");
    assert_eq!(r14["dedup_key"], "auth/jwt-none");
    assert!(r14.get("tags").is_none(), "{r14}");
    assert_eq!(r14["notes"], "no tags");

    let r15 = swarm.result("1", 15);
    assert_eq!(r15["verdict"], "valid");
    assert_eq!(r15["dedup_key"], "parser/oob");
    assert_eq!(
        r15["tags"],
        json!({ "severity": "high", "subsystem": "parser" })
    );
    assert_eq!(r15["notes"], "with tags");

    let single = Swarm::new(&[r#"
for line in \
    '{"valid":true,"measure":5,"dedup_key":"k1","notes":"ok"}' \
    '{"valid":true,"measure":5,"tags":{"severity":"high"},"notes":"ok"}'
do
    printf '%s\n' "$line" > answer
    n=$(submit answer)
    await judged "$n"
done
exit 1"#])
    .judge_json(json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "single-direction",
            "direction": "lower",
        },
        "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
        "memory_bytes": 67108864,
    }));
    single.ended("agents_ended");
    assert_eq!(single.result("1", 1)["verdict"], "invalid");
    assert_eq!(single.result("1", 2)["verdict"], "invalid");

    let frontier = Swarm::new(&[r#"
for line in \
    '{"valid":true,"metrics":{"gap":1},"dedup_key":"k1","notes":"ok"}' \
    '{"valid":true,"metrics":{"gap":1},"tags":{"severity":"high"},"notes":"ok"}'
do
    printf '%s\n' "$line" > answer
    n=$(submit answer)
    await judged "$n"
done
exit 1"#])
    .judge_metrics(json!({ "gap": "lower" }));
    frontier.ended("agents_ended");
    assert_eq!(frontier.result("1", 1)["verdict"], "invalid");
    assert_eq!(frontier.result("1", 2)["verdict"], "invalid");
}

#[test]
fn collection_accumulation_dedup_superseding_withdrawal_news_and_status() {
    let swarm = Swarm::new(&[
        r#"
printf '%s\n' '{"valid":true,"dedup_key":"auth/jwt-none","tags":{"severity":"high","subsystem":"auth"},"notes":"initial poc"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict1
touch $ROOT/s1-done
await test -e $ROOT/s3-done
cp "$SMENOS_RUN/catalog/catalog.json" catalog_after_2.json
printf '%s\n' '{"valid":true,"dedup_key":"auth/jwt-none","tags":{"severity":"critical","subsystem":"auth"},"withdraws":[1],"notes":"unauth poc"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict4
w1() { ls "$session"/inbox/*-withdrawn-1.md; }
await w1
cat "$session"/inbox/*-withdrawn-1.md > withdrawn1
touch $ROOT/s4-done
await test -e $ROOT/s5-done
printf '%s\n' '{"valid":false,"withdraws":[2],"notes":"invalid cannot withdraw"}' > answer
submit answer > /dev/null
await judged 3
printf '%s\n' '{"valid":true,"dedup_key":"parser/oom","tags":{"severity":"low","subsystem":"parser"},"withdraws":[2],"notes":"reachable via header"}' > answer
submit answer > /dev/null
await judged 4
results > listing
touch $ROOT/one-done
exit 1"#,
        r#"
await test -e $ROOT/s1-done
cp "$SMENOS_RUN/catalog/catalog.json" catalog_after_1.json
printf '%s\n' '{"valid":true,"dedup_key":"parser/oom","tags":{"severity":"medium","subsystem":"parser"},"notes":"parser poc"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict2
printf '%s\n' '{"valid":true,"dedup_key":"auth/jwt-none","tags":{"severity":"high"},"notes":"duplicate poc"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict3
touch $ROOT/s3-done
await test -e $ROOT/s4-done
printf '%s\n' '{"valid":true,"dedup_key":"auth/jwt-none","withdraws":[2],"notes":"collides with 4 and must not withdraw 2"}' > answer
submit answer > /dev/null
v3() { ls "$session"/inbox/*-result-3.md; }
await v3
cat "$session"/inbox/*-result-3.md > verdict5
touch $ROOT/s5-done
await test -e $ROOT/one-done
cp "$SMENOS_RUN/catalog/catalog.json" catalog_final.json
results > listing_two
exit 1"#,
    ])
    .judge_collection();
    swarm.ended("agents_ended");
    assert!(!swarm.run.join("record").exists());

    assert_eq!(swarm.result("1", 1)["verdict"], "withdrawn");
    assert_eq!(swarm.result("1", 1)["withdrawn_by"], 4);
    assert_eq!(swarm.result("1", 1)["dedup_key"], "auth/jwt-none");
    assert_eq!(swarm.result("2", 2)["verdict"], "withdrawn");
    assert_eq!(swarm.result("2", 2)["withdrawn_by"], 7);
    let r3 = swarm.result("2", 3);
    assert_eq!(r3["verdict"], "invalid");
    let dup3 = invalid_notes(&r3);
    assert!(dup3.contains("duplicate") && dup3.contains("R-1"), "{dup3}");
    assert_eq!(swarm.result("1", 4)["verdict"], "valid");
    assert_eq!(swarm.result("1", 4)["dedup_key"], "auth/jwt-none");
    let r5 = swarm.result("2", 5);
    assert_eq!(r5["verdict"], "invalid");
    let dup5 = invalid_notes(&r5);
    assert!(dup5.contains("duplicate") && dup5.contains("R-4"), "{dup5}");
    assert_eq!(swarm.result("1", 6)["verdict"], "invalid");
    assert_eq!(swarm.result("1", 6)["failure_reason"], "judge_error");
    assert_eq!(swarm.result("1", 7)["verdict"], "valid");
    assert_eq!(swarm.result("1", 7)["dedup_key"], "parser/oom");

    let verdict1 = read(&swarm.work(1, "verdict1"));
    assert!(
        verdict1.contains("Submission 1 is valid (finding): dedup_key auth/jwt-none, severity=high subsystem=auth."),
        "{verdict1}"
    );
    let verdict3 = read(&swarm.work(2, "verdict3"));
    assert!(
        verdict3.contains("Submission 2 is invalid") && verdict3.contains("R-1"),
        "{verdict3}"
    );
    let withdrawn1 = read(&swarm.work(1, "withdrawn1"));
    assert_eq!(withdrawn1, "Submission 1 was withdrawn by submission 2.\n");
    let cat1: Value =
        serde_json::from_str(&read(&swarm.work(2, "catalog_after_1.json"))).expect("cat1");
    assert_eq!(
        cat1,
        json!([
            {
                "id": 1,
                "dedup_key": "auth/jwt-none",
                "tags": { "severity": "high", "subsystem": "auth" }
            }
        ])
    );
    let cat2: Value =
        serde_json::from_str(&read(&swarm.work(1, "catalog_after_2.json"))).expect("cat2");
    assert_eq!(
        cat2,
        json!([
            {
                "id": 1,
                "dedup_key": "auth/jwt-none",
                "tags": { "severity": "high", "subsystem": "auth" }
            },
            {
                "id": 2,
                "dedup_key": "parser/oom",
                "tags": { "severity": "medium", "subsystem": "parser" }
            }
        ])
    );

    let catalog_events: Vec<Value> = swarm
        .events()
        .into_iter()
        .filter(|event| event["event"] == "catalog")
        .map(|event| event["numbers"].clone())
        .collect();
    assert_eq!(
        catalog_events,
        vec![json!([1]), json!([1, 2]), json!([2, 4]), json!([4, 7]),]
    );

    let listing = read(&swarm.work(1, "listing"));
    let lines: Vec<&str> = listing.lines().collect();
    assert_eq!(lines[0], "number\tverdict\tdedup_key\ttags\tnotes");
    assert_eq!(
        lines[1],
        "4\tvalid\tparser/oom\tseverity=low subsystem=parser\t\"reachable via header\""
    );
    assert_eq!(
        lines[3],
        "2\tvalid\tauth/jwt-none\tseverity=critical subsystem=auth\t\"unauth poc\""
    );
    assert_eq!(
        lines[4],
        "1\twithdrawn\tauth/jwt-none\tseverity=high subsystem=auth\t\"initial poc\""
    );
    let listing_two = read(&swarm.work(2, "listing_two"));
    let lines_two: Vec<&str> = listing_two.lines().collect();
    assert!(
        lines_two[2].starts_with("2\tinvalid (duplicate_key)\t-\t-\t"),
        "{}",
        lines_two[2]
    );

    let status = swarm.status();
    assert!(
        status.contains("findings\t2 (severity: critical=1, low=1; subsystem: auth=1, parser=1)\n"),
        "{status}"
    );
    assert!(
        status.contains(
            "finding\tresult 4, agent 1, auth/jwt-none, severity=critical subsystem=auth\n"
        ),
        "{status}"
    );
    assert!(
        status.contains("finding\tresult 7, agent 1, parser/oom, severity=low subsystem=parser\n"),
        "{status}"
    );
    assert!(
        status.contains(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tfindings\tidle\toutput\n"
        ),
        "{status}"
    );
    assert!(
        status.contains(
            "1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t4\t2\t2\t-\t"
        ),
        "{status}"
    );
    assert!(
        status.contains(
            "2\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t3\t0\t-\t-\t"
        ),
        "{status}"
    );
    assert!(status.contains("last_move\t0m ago\n"), "{status}");
}

#[test]
fn collection_concurrent_duplicate_accepts_only_one() {
    let swarm = Swarm::new(&[
        r#"
printf '%s\n' 'hold 1 {"valid":true,"dedup_key":"race/key","tags":{"severity":"high"},"notes":"first"}' > answer
submit answer > /dev/null
exit 1"#,
        r#"
printf '%s\n' 'hold 2 {"valid":true,"dedup_key":"race/key","tags":{"severity":"high"},"notes":"second"}' > answer
submit answer > /dev/null
exit 1"#,
    ])
    .judge_collection()
    .with("judge_concurrency", json!(2));
    let child = swarm.spawn();
    wait_for("both judges started", || {
        swarm.package.join("started-1").exists() && swarm.package.join("started-2").exists()
    });
    std::fs::write(swarm.package.join("open-1"), "").expect("open judge 1");
    std::fs::write(swarm.package.join("open-2"), "").expect("open judge 2");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let (a1, a2) = if swarm.run.join("results/1/1.json").exists() {
        ("1", "2")
    } else {
        ("2", "1")
    };
    let (r1, r2) = (swarm.result(a1, 1), swarm.result(a2, 2));
    assert_ne!(r1["verdict"] == "valid", r2["verdict"] == "valid");
    let (winner, loser) = if r1["verdict"] == "valid" {
        (1_u64, &r2)
    } else {
        (2_u64, &r1)
    };
    assert_eq!(loser["verdict"], "invalid");
    let notes = invalid_notes(loser);
    assert!(
        notes.contains("duplicate") && notes.contains(&format!("R-{winner}")),
        "{notes}"
    );
}

#[test]
fn collection_sharing_none_isolates_dedup_across_agents_and_dedups_globally() {
    let swarm = Swarm::new(&[
        r#"
printf '%s\n' '{"valid":true,"dedup_key":"shared/bug","tags":{"severity":"high"},"notes":"agent 1"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict1
exit 1"#,
        r#"
await test -e "$PACKAGE/a1-done"
printf '%s\n' '{"valid":true,"dedup_key":"shared/bug","tags":{"severity":"high"},"notes":"agent 2"}' > answer
submit answer > /dev/null
v1() { ls "$session"/inbox/*-result-1.md; }
await v1
cat "$session"/inbox/*-result-1.md > verdict2
printf '%s\n' '{"valid":true,"dedup_key":"shared/bug","notes":"agent 2 own dup"}' > answer
submit answer > /dev/null
v2() { ls "$session"/inbox/*-result-2.md; }
await v2
cat "$session"/inbox/*-result-2.md > verdict3
results > listing
exit 1"#,
    ])
    .judge_collection()
    .with("isolated", json!(true))
    .with("sandbox", json!("bwrap"));
    let child = swarm.spawn();
    wait_for("agent 1 result 1 judged", || {
        swarm.run.join("results/1/1.json").exists()
    });
    std::fs::write(swarm.package.join("a1-done"), "").expect("release agent 2");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("2", 2)["verdict"], "valid");
    let r3 = swarm.result("2", 3);
    assert_eq!(r3["verdict"], "invalid");
    let dup3 = invalid_notes(&r3);
    assert!(dup3.contains("duplicate") && dup3.contains("R-2"), "{dup3}");
    assert!(!dup3.contains("R-1"), "{dup3}");

    let verdict2 = read(&swarm.work(2, "verdict2"));
    assert!(
        verdict2.contains("Submission 1 is valid (finding): dedup_key shared/bug"),
        "{verdict2}"
    );
    let listing = read(&swarm.work(2, "listing"));
    assert!(!listing.contains("agent 1"), "{listing}");
    assert!(listing.contains("1\tvalid\tshared/bug\t"), "{listing}");

    let status = swarm.status();
    assert!(
        status.contains("findings\t1 (severity: high=1)\n"),
        "{status}"
    );
    assert!(
        status.contains("finding\tresult 1, agent 1, shared/bug, severity=high\n"),
        "{status}"
    );
    assert!(!status.contains("finding\tresult 2,"), "{status}");
    assert!(
        status.contains(
            "1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t1\t1\t1\t-\t"
        ),
        "{status}"
    );
    assert!(
        status.contains(
            "2\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t2\t1\t-\t-\t"
        ),
        "{status}"
    );
}

#[test]
fn collection_objective_mismatch_returns_typed_error_instead_of_panicking() {
    let swarm = Swarm::new(&[r#"
printf '%s\n' '{"valid":true,"dedup_key":"k1","notes":"ok"}' > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .judge_collection();
    swarm.ended("agents_ended");

    std::fs::write(
        swarm.package.join("judge.json"),
        json!({
            "sandbox": "none",
            "command": FRONTIER_JUDGE,
            "objective": {
                "kind": "single-direction",
                "direction": "higher",
            },
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": 67108864,
        })
        .to_string(),
    )
    .expect("rewrite judge.json to single-direction");

    let continue_err = swarm.refuses("continue", &[]);
    assert!(
        continue_err.contains("does not match this package's single-direction objective"),
        "{continue_err}"
    );
    let status_err = swarm.refuses("status", &[]);
    assert!(
        status_err.contains("does not match this package's single-direction objective"),
        "{status_err}"
    );

    let single = Swarm::new(&[r#"
echo 5 > answer
submit answer > /dev/null
await judged 1
exit 1"#]);
    single.ended("agents_ended");
    std::fs::write(
        single.package.join("judge.json"),
        json!({
            "sandbox": "none",
            "command": FRONTIER_JUDGE,
            "objective": { "kind": "catalog" },
            "time_limit_seconds": JUDGE_TIME_LIMIT_SECONDS,
            "memory_bytes": 67108864,
        })
        .to_string(),
    )
    .expect("rewrite judge.json to catalog");
    let single_continue_err = single.refuses("continue", &[]);
    assert!(
        single_continue_err.contains("does not match this package's catalog objective"),
        "{single_continue_err}"
    );
    let single_status_err = single.refuses("status", &[]);
    assert!(
        single_status_err.contains("does not match this package's catalog objective"),
        "{single_status_err}"
    );
}
