use super::*;

#[test]
fn config_rejects_unknown_runner_role_and_missing_required_native_top_level_keys() {
    for legacy_role in [
        json!({
            "name": "worker",
            "count": 1,
            "brief": "/tmp/brief.md",
            "runner": {
                "program": "/bin/sh",
                "model": "custom-model",
                "state_dir": "/tmp",
                "allow_host_network": true,
            },
        }),
        json!({
            "name": "worker",
            "count": 1,
            "runner": {
                "program": "/bin/sh",
                "model": "custom-model",
                "state_dir": "/tmp",
                "allow_host_network": true,
            },
        }),
    ] {
        let legacy_attempt = Swarm::new(&["exit 1"])
            .with("sandbox", json!("bwrap"))
            .with("agents", json!([legacy_role]));
        let legacy_err = legacy_attempt.refused();
        assert!(
            legacy_err.contains("unknown field `runner`"),
            "expected unknown field `runner`, got: {legacy_err}"
        );
    }

    let auth_overlap = Swarm::new(&["exit 1"]);
    let brief_in_auth = auth_overlap
        .root
        .join("smenos-config/accounts/openai/secret-brief.md");
    std::fs::write(&brief_in_auth, "secret\n").expect("write brief in auth dir");
    let auth_overlap_err = auth_overlap
        .with(
            "agents",
            json!([{ "name": "worker", "count": 1, "brief": &brief_in_auth }]),
        )
        .refused();
    assert!(
        auth_overlap_err.contains("credential director"),
        "{auth_overlap_err}"
    );

    let sym_brief_swarm = Swarm::new(&["exit 1"]);
    let real_brief = sym_brief_swarm.brief("real.md", b"real brief\n");
    let link_brief = sym_brief_swarm.root.join("link.md");
    std::os::unix::fs::symlink(&real_brief, &link_brief).expect("symlink brief");
    let sym_brief_err = sym_brief_swarm
        .with(
            "agents",
            json!([{ "name": "worker", "count": 1, "brief": &link_brief }]),
        )
        .refused();
    assert!(sym_brief_err.contains("is a symlink"), "{sym_brief_err}");

    for missing_key in ["package", "agents", "minutes", "budget_dollars"] {
        let mut swarm = Swarm::new(&["exit 1"]);
        swarm
            .config
            .as_object_mut()
            .expect("config object")
            .remove(missing_key);
        let err = swarm.refused();
        assert!(
            err.contains(&format!("missing field `{missing_key}`")),
            "expected missing field `{missing_key}`, got: {err}"
        );
    }
    for missing_key in ["model", "prices"] {
        let mut swarm = Swarm::new(&["exit 1"]);
        swarm
            .config
            .as_object_mut()
            .expect("config object")
            .remove(missing_key);
        let err = swarm.refused();
        assert!(
            err.contains(missing_key),
            "expected {missing_key} error for homogeneous agents, got: {err}"
        );
    }

    let rejected_agent_program = Swarm::new(&["exit 1"]).with("agent_program", json!("/bin/true"));
    let agent_program_err = rejected_agent_program.refused();
    assert!(
        agent_program_err.contains("unknown field `agent_program`"),
        "expected unknown field `agent_program`, got: {agent_program_err}"
    );

    let (port, _seen) = spawn_mock_model_server(|_, _| {
        (200, "text/event-stream", openai_sse_message("Defaults ok."))
    });
    let mut defaulted_swarm = Swarm::new(&["exit 1"])
        .built_in_agent()
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
        .with("minutes", json!(1.0));
    write_valid_openai_auth(&defaulted_swarm);
    for optional_key in [
        "reasoning_effort",
        "bash_timeout_seconds",
        "context_window_tokens",
    ] {
        defaulted_swarm
            .config
            .as_object_mut()
            .expect("config object")
            .remove(optional_key);
    }
    defaulted_swarm.ended("agents_finished");
}

#[test]
fn config_rejects_sharing_ledger_and_ledger_seed_before_starting_any_agent() {
    for legacy_sharing in ["ledger", "folder", "none"] {
        let sharing_attempt = Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"])
            .with("sharing", json!(legacy_sharing));
        let sharing_err = sharing_attempt.refused();
        assert!(
            sharing_err.contains("unknown field `sharing`"),
            "expected sharing {legacy_sharing:?} to be rejected, got: {sharing_err}"
        );
        assert!(!sharing_attempt.root.join("agent-ran").exists());
        assert!(!sharing_attempt.run.join("agents").exists());
        assert!(!sharing_attempt.run.join("journal.jsonl").exists());
    }

    for isolated in [false, true] {
        let seed_attempt =
            Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"]).with("isolated", json!(isolated));
        let seed_dir = seed_attempt.root.join("seed");
        std::fs::create_dir_all(&seed_dir).expect("create seed dir");
        for seed_val in [json!(&seed_dir), Value::Null, json!("relative-seed")] {
            let attempt = Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"])
                .with("isolated", json!(isolated))
                .with("ledger_seed", seed_val);
            let err = attempt.refused();
            assert!(
                err.contains("unknown field `ledger_seed`"),
                "expected unknown field `ledger_seed` under isolated={isolated}, got: {err}"
            );
            assert!(!attempt.root.join("agent-ran").exists());
            assert!(!attempt.run.join("agents").exists());
            assert!(!attempt.run.join("journal.jsonl").exists());
        }
    }

    let valid_swarm = Swarm::new(&["exit 1"]);
    valid_swarm.ended_failed("agents_ended");
    let agent1_cfg: Value =
        serde_json::from_str(&read(&valid_swarm.run.join("agents/1/config.json")))
            .expect("agent 1 config");
    assert!(
        agent1_cfg.get("ledger_seed").is_none(),
        "ledger_seed must never appear in agent config: {agent1_cfg}"
    );
    let seed_path = valid_swarm.root.join("seed");
    let cont_with_seed = valid_swarm.with("ledger_seed", json!(seed_path));
    let cont_err = cont_with_seed.refuses("continue", &[]);
    assert!(
        cont_err.contains("unknown field `ledger_seed`"),
        "expected continue to reject `ledger_seed`, got: {cont_err}"
    );
    let agent1_cfg_after: Value =
        serde_json::from_str(&read(&cont_with_seed.run.join("agents/1/config.json")))
            .expect("agent 1 config after refused continue");
    assert!(agent1_cfg_after.get("ledger_seed").is_none());

    let ledger_cli = swarm_command()
        .args(["ledger", "status"])
        .output()
        .expect("invoke removed swarm ledger subcommand");
    assert_eq!(ledger_cli.status.code(), Some(2));
    assert!(
        !String::from_utf8_lossy(&ledger_cli.stderr).contains("swarm ledger"),
        "usage must not advertise swarm ledger: {}",
        String::from_utf8_lossy(&ledger_cli.stderr)
    );
}

#[test]
fn two_role_run_with_custom_falsifier_brief_withdraws_flawed_constructor_record() {
    let stances_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("stances");
    assert!(
        !stances_dir.exists(),
        "built-in stances directory must not exist: {}",
        stances_dir.display()
    );

    let challenge_judge = r#"
set -eu
mode=$(sed -n '1p' submission.txt)
case "$mode" in
  construct)
    claim=$(sed -n '2p' submission.txt)
    echo "{\"valid\":true,\"measure\":$claim,\"notes\":\"accepted candidate construction\"}"
    ;;
  challenge)
    target=$(sed -n '2p' submission.txt)
    witness=$(sed -n '3p' submission.txt)
    if [ -f "/results/1/$target/submission.txt" ] \
        && grep -q "flawed-reduction" "/results/1/$target/submission.txt" \
        && [ "$witness" = "counterexample:x=0" ]; then
      echo "{\"valid\":true,\"measure\":10,\"notes\":\"falsified result $target with $witness\",\"withdraws\":[$target]}"
    else
      echo '{"valid":false,"notes":"challenge did not falsify target"}'
    fi
    ;;
  *)
    echo '{"valid":false,"failure_reason":"invalid_submission","notes":"unknown mode"}'
    ;;
esac
"#;

    let falsifier_text =
        "Custom falsifier brief: submit concrete counterexamples to withdraw unsound records.\n";
    let swarm = Swarm::new(&[
        r#"
printf 'construct\n42\nflawed-reduction\n' > submission.txt
n=$(submit submission.txt)
await judged "$n"
w() { ls "$session"/inbox/*-withdrawn-1.md >/dev/null 2>&1; }
await w
cat "$session"/inbox/*-withdrawn-1.md > withdrawn_notice
exit 1
"#,
        r#"
r1_valid() { test -f "$SMENOS_RUN/record/record.json"; }
await r1_valid
test ! -e "$SMENOS_RUN/results" || exit 4
grep -q 'flawed-reduction' "$SMENOS_RUN/record/submission.txt" || exit 3
target=$(python3 -c 'import json, os; print(json.load(open(os.environ["SMENOS_RUN"] + "/record/record.json"))["id"])')
printf 'challenge\n%s\ncounterexample:x=0\n' "$target" > submission.txt
c=$(submit submission.txt)
until results | grep -q "^$c	"; do sleep 0.02; done
results > after_challenge
exit 1
"#,
    ])
    .judge_json(json!({
        "command": challenge_judge,
        "sandbox": "bwrap",
        "mount_results": true,
        "objective": {"kind": "single-direction", "direction": "higher"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }))
    .with("sandbox", json!("bwrap"));
    let falsifier_brief = swarm.brief("falsifier.md", falsifier_text.as_bytes());
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "constructor", "count": 1 },
            { "name": "falsifier", "count": 1, "brief": falsifier_brief },
        ]),
    );

    swarm.ended("agents_ended");

    let task1 = read(&swarm.run.join("agents/1/task.md"));
    assert!(!task1.contains("## Brief"), "{task1}");
    let task2 = read(&swarm.run.join("agents/2/task.md"));
    assert!(!task2.contains("You are agent"), "{task2}");
    assert!(task2.contains(falsifier_text.trim()), "{task2}");
    assert!(!task2.contains("## Ledger"), "{task2}");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "withdrawn", "{r1}");
    assert_eq!(r1["withdrawn_by"], 2, "{r1}");
    assert!(r1.get("uses").is_none(), "{r1}");

    let r2 = swarm.result("2", 2);
    assert_eq!(r2["verdict"], "valid", "{r2}");
    assert_eq!(r2["measure"], 10.0, "{r2}");
    assert!(
        r2["notes"]
            .as_str()
            .expect("r2 notes")
            .contains("falsified result 1"),
        "{r2}"
    );

    assert_eq!(
        read(&swarm.work(1, "withdrawn_notice")),
        "Submission 1 was withdrawn.\n"
    );
    let rec_meta: Value =
        serde_json::from_str(&read(&swarm.run.join("record/record.json"))).expect("record.json");
    assert_eq!(rec_meta, json!({ "id": 2, "measure": 10.0 }));
    let after_challenge = read(&swarm.work(2, "after_challenge"));
    assert_eq!(
        after_challenge,
        "number\tverdict\tmeasure\trecord\tnotes\n1\tvalid\t10\trecord\t\"falsified result 1 with counterexample:x=0\"\n",
        "{after_challenge}"
    );
    let status = swarm.status();
    assert!(
        status.contains("\nrecord\tresult 2, agent 2, measure 10\n"),
        "{status}"
    );
    assert!(!status.contains("\nledger\t"), "{status}");
}

#[test]
fn judge_rejects_verify_field_and_runs_preflight_parallel_command_recheck_and_withdraws() {
    let rejected = Swarm::new(&["touch \"$ROOT/agent-ran\"\nexit 1"]).judge_json(json!({
        "verify": {
            "command": "true",
            "sandbox": "bwrap",
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        },
        "command": "echo '{\"valid\":true,\"measure\":1}'",
        "sandbox": "bwrap",
        "objective": {"kind": "single-direction", "direction": "higher"},
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    }));
    let verify_err = rejected.refused();
    assert!(
        verify_err.contains("unknown field `verify`"),
        "expected judge.json verify key to be rejected, got: {verify_err}"
    );
    assert!(!rejected.root.join("agent-ran").exists());
    assert!(!rejected.run.join("journal.jsonl").exists());

    let preflight_cmd = r#"set -eu
test "${SMENOS_PREFLIGHT:-}" = "1"
test -z "${SMENOS_VERIFY_STDOUT:-}"
test -z "${SMENOS_VERIFY_STDERR:-}"
mode=$(sed -n '1p' answer)
if [ "$mode" = "bad-pre" ]; then
  echo '{"valid":false,"notes":"rejected in preflight"}'
  exit 1
fi
"#;

    let judge_cmd = r#"set -eu
test -z "${SMENOS_PREFLIGHT:-}"
test -z "${SMENOS_VERIFY_STDOUT:-}"
test -z "${SMENOS_VERIFY_STDERR:-}"
mode=$(sed -n '1p' answer)
val=$(sed -n '2p' answer)
touch started
if [ "$mode" = "hold" ]; then
  until [ -e /package/open-sub-2 ]; do sleep 0.02; done
  echo "{\"valid\":true,\"measure\":$val,\"notes\":\"held-$SMENOS_SUBMISSION\"}"
else
  echo "{\"valid\":true,\"measure\":$val,\"notes\":\"prelim-$SMENOS_SUBMISSION\"}"
fi
"#;

    let recheck_cmd = r#"python3 - <<'PY'
import json, os

assert "SMENOS_VERIFY_STDOUT" not in os.environ
assert "SMENOS_VERIFY_STDERR" not in os.environ
assert "SMENOS_PREFLIGHT" not in os.environ

with open(os.environ["SMENOS_JUDGMENT"]) as fh:
    judgment = json.load(fh)
with open(os.environ["SMENOS_COMMIT_DELTA"]) as fh:
    delta = json.load(fh)

committed = [entry["number"] for entry in delta["committed"]]
assert committed == [2], f"expected [2] in commit delta, got {committed}"
r2_file = os.path.join(os.environ["SMENOS_RESULTS"], "1", "2", "answer")
assert os.path.isfile(r2_file), f"expected {r2_file} mounted read-only"
judgment["withdraws"] = [2]
judgment["notes"] = "rechecked-and-withdrew-2"
print(json.dumps(judgment))
PY"#;

    let swarm = Swarm::new(&[r#"
printf 'bad-pre\n0\n' > answer
submit answer > /dev/null
await judged 1
printf 'hold\n10\n' > answer
submit answer > /dev/null
await test -e "$PACKAGE/sub2-started"
printf 'supersede\n25\n' > answer
submit answer > /dev/null
await judged 3
exit 1
"#])
    .with("sandbox", json!("bwrap"))
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "command": judge_cmd,
        "sandbox": "bwrap",
        "mount_results": true,
        "objective": {"kind": "single-direction", "direction": "higher"},
        "time_limit_seconds": 30,
        "memory_bytes": 134217728,
        "preflight": {
            "command": preflight_cmd,
            "time_limit_seconds": 15,
            "memory_bytes": 67108864,
        },
        "recheck": {
            "command": recheck_cmd,
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
    }));

    let child = swarm.spawn();
    wait_for("sub 1 failed preflight and sub 2 held in judge", || {
        swarm.run.join("results/1/1.json").exists()
            && swarm.run.join("judge/2/work/started").exists()
    });
    std::fs::write(swarm.package.join("sub2-started"), "").expect("mark sub 2 started");
    wait_for("sub 3 buffered in ready", || {
        swarm.run.join("judge/3").is_dir() && !swarm.run.join("judge/3/work").exists()
    });
    std::fs::write(swarm.package.join("open-sub-2"), "").expect("open sub 2");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "invalid", "{r1}");
    assert_eq!(r1["failure_reason"], "preflight", "{r1}");
    assert_eq!(r1["notes"], "rejected in preflight", "{r1}");

    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "withdrawn", "{r2}");
    assert_eq!(r2["withdrawn_by"], 3, "{r2}");

    let r3 = swarm.result("1", 3);
    assert_eq!(r3["verdict"], "valid", "{r3}");
    assert_eq!(r3["measure"], 25.0, "{r3}");
    assert_eq!(r3["notes"], "rechecked-and-withdrew-2", "{r3}");

    let rechecks = swarm.events_named("recheck");
    assert_eq!(rechecks.len(), 1, "{rechecks:?}");
    assert_eq!(rechecks[0]["number"], 3);
    assert_eq!(read(&swarm.run.join("record/answer")), "supersede\n25\n");
    assert_judge_dir_empty(&swarm);
}

#[test]
fn tagged_objective_validation_and_legacy_config_rejection() {
    for legacy_judge in [
        json!({
            "command": JUDGE,
            "direction": "lower",
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "metrics": { "a": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "collection": true,
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": JUDGE,
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": JUDGE,
            "objective": { "kind": "unknown-kind" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": JUDGE,
            "objective": { "kind": "single-direction", "direction": "lower", "min_delta": -0.1 },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": JUDGE,
            "objective": { "kind": "single-direction", "direction": "lower", "extra": 1 },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": { "kind": "pareto-frontier", "metrics": {} },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": {
                "kind": "pareto-frontier",
                "metrics": { "a": "lower" },
                "epsilon": { "unknown": 0.1 }
            },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": {
                "kind": "pareto-frontier",
                "metrics": { "a": "lower" },
                "epsilon": { "a": -0.01 }
            },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": {
                "kind": "pareto-frontier",
                "metrics": { "a": "lower" },
                "max_entries": 0
            },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
        json!({
            "command": FRONTIER_JUDGE,
            "objective": { "kind": "catalog", "extra": true },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }),
    ] {
        let attempt = Swarm::new(&["touch \"$ROOT/ran\"\nexit 1"]).judge_json(legacy_judge.clone());
        let err = attempt.refused();
        assert!(
            !err.is_empty(),
            "expected invalid judge.json {legacy_judge} to be refused"
        );
        assert!(!attempt.root.join("ran").exists());
        assert!(!attempt.run.join("journal.jsonl").exists());
    }

    let valid_judge = json!({
        "command": JUDGE,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    });
    for (bad_key, bad_val, expected) in [
        ("sharing", json!("folder"), "unknown field `sharing`"),
        ("sharing", json!("none"), "unknown field `sharing`"),
        ("record_news", json!(false), "unknown field `record_news`"),
        ("record_news", json!(true), "unknown field `record_news`"),
        (
            "agents",
            json!([{ "name": "worker", "count": 1, "mount_results": false }]),
            "unknown field `mount_results`",
        ),
        (
            "max_pending_per_agent",
            json!(2),
            "unknown field `max_pending_per_agent`",
        ),
        (
            "end_warning_minutes",
            json!(1.0),
            "unknown field `end_warning_minutes`",
        ),
    ] {
        let attempt = Swarm::new(&["touch \"$ROOT/ran\"\nexit 1"])
            .judge_json(valid_judge.clone())
            .with("minutes", json!(1.0))
            .with(bad_key, bad_val);
        let err = attempt.refused();
        assert!(
            err.contains(expected),
            "expected {expected:?} for {bad_key}, got: {err}"
        );
        assert!(!attempt.root.join("ran").exists());
    }

    let ok = Swarm::new(&["exit 1"]).judge_json(valid_judge);
    ok.ended_failed("agents_ended");
    let start_events = ok.events_named("start");
    assert_eq!(start_events.len(), 1);
    assert_eq!(start_events[0]["isolated"], false);
    assert!(start_events[0].get("sharing").is_none());

    for subcmd in ["replace", "modify"] {
        let mount_flag_err = ok.refuses(subcmd, &["1", "--mount-results", "false"]);
        assert!(
            mount_flag_err.contains("unknown flag \"--mount-results\""),
            "{mount_flag_err}"
        );
    }
    let results_extra = Command::new(ok.run.join("bin/results"))
        .arg("extra")
        .output()
        .expect("run bin/results with extra arg");
    assert_eq!(results_extra.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&results_extra.stderr).contains("unexpected argument \"extra\""),
        "{}",
        String::from_utf8_lossy(&results_extra.stderr)
    );
    for removed_subcmd in ["submit", "retract"] {
        let top_out = swarm_command()
            .arg(removed_subcmd)
            .output()
            .expect("run removed top-level subcmd");
        assert_eq!(top_out.status.code(), Some(2));
        let top_err = String::from_utf8_lossy(&top_out.stderr);
        assert!(!top_err.contains("smenos submit"), "{top_err}");
        assert!(!top_err.contains("smenos retract"), "{top_err}");
    }
    let bare_results = swarm_command()
        .arg("results")
        .output()
        .expect("run bare smenos results");
    assert_eq!(bare_results.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&bare_results.stderr).contains("smenos results <run>"),
        "{}",
        String::from_utf8_lossy(&bare_results.stderr)
    );
}

#[test]
fn single_direction_min_delta_hysteresis_baton_metadata_and_record_json_filename_rejection() {
    let seed_collision = Swarm::new(&["exit 1"]).judge_json(json!({
        "sandbox": "none",
        "command": JUDGE,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    std::fs::create_dir_all(seed_collision.package.join("record")).expect("create package record");
    std::fs::write(seed_collision.package.join("record/record.json"), "9\n")
        .expect("write colliding seed record.json");
    let seed_err = seed_collision.refused();
    assert!(seed_err.contains("record.json"), "{seed_err}");

    let swarm = Swarm::new(&[r#"
for val in 8.5 8.0 7.9 6.0 5.5; do
    echo "$val" > answer
    n=$(submit answer)
    await judged "$n"
done
echo 1.0 > record.json
submit record.json > raw_rec_out 2> raw_rec_err
echo $? > raw_rec_code
echo 1.0 > answer
submit --replaces 1 answer > rep_out 2> rep_err
echo $? > rep_code
results > listing
exit 1
"#])
    .starting_record("10.0\n")
    .judge_json(json!({
        "sandbox": "none",
        "command": JUDGE,
        "objective": { "kind": "single-direction", "direction": "lower", "min_delta": 2.0 },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    swarm.ended("agents_ended");

    let record_events: Vec<u64> = swarm
        .events_named("record")
        .iter()
        .map(|e| e["number"].as_u64().expect("record number"))
        .collect();
    assert_eq!(record_events, [0, 3, 5]);

    let baton_meta: Value =
        serde_json::from_str(&read(&swarm.run.join("record/record.json"))).expect("record.json");
    assert_eq!(baton_meta, json!({ "id": 5, "measure": 5.5 }));
    assert_eq!(read(&swarm.run.join("record/answer")), "5.5\n");

    assert!(!swarm.run.join("results/1/6.json").exists());
    assert_eq!(read(&swarm.work(1, "raw_rec_code")), "1\n");
    assert!(read(&swarm.work(1, "raw_rec_err")).contains("record.json"));
    assert_eq!(read(&swarm.work(1, "rep_code")), "1\n");
    assert!(read(&swarm.work(1, "rep_err")).contains("unknown flag"));
}

#[test]
fn pareto_frontier_epsilon_dominance_and_crowding_thinning_syncs_frontier_baton() {
    let swarm = Swarm::new(&[r#"
cp "$SMENOS_RUN/frontier/frontier.json" initial_frontier.json
submit_point() {
    printf '%s\n' "$1" > answer
    n=$(submit answer)
    await judged "$n"
}
submit_point '{"valid":true,"metrics":{"loss":10.0,"speed":10.0},"notes":"SECRET_NOTE_1"}'
submit_point '{"valid":true,"metrics":{"loss":9.6,"speed":10.9},"notes":"SECRET_NOTE_2"}'
submit_point '{"valid":true,"metrics":{"loss":1.0,"speed":1.0},"notes":"SECRET_NOTE_3"}'
submit_point '{"valid":true,"metrics":{"loss":20.0,"speed":100.0},"notes":"SECRET_NOTE_4"}'
submit_point '{"valid":true,"metrics":{"loss":9.0,"speed":12.0},"notes":"SECRET_NOTE_5"}'
cp "$SMENOS_RUN/frontier/frontier.json" before_thin_frontier.json
ls "$SMENOS_RUN/frontier" | sort > before_thin_entries
submit_point '{"valid":true,"metrics":{"loss":8.2,"speed":14.0},"notes":"SECRET_NOTE_6"}'
cp "$SMENOS_RUN/frontier/frontier.json" final_frontier.json
ls "$SMENOS_RUN/frontier" | sort > final_entries
results > listing
exit 1
"#])
    .with("sandbox", json!("bwrap"))
    .judge_json(json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "pareto-frontier",
            "metrics": { "loss": "lower", "speed": "higher" },
            "epsilon": { "loss": 0.5, "speed": 1.0 },
            "max_entries": 3
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    swarm.ended("agents_ended");

    let initial: Value =
        serde_json::from_str(&read(&swarm.work(1, "initial_frontier.json"))).expect("initial");
    assert_eq!(initial, json!([]));

    let before_thin: Value =
        serde_json::from_str(&read(&swarm.work(1, "before_thin_frontier.json")))
            .expect("before_thin");
    assert_eq!(
        before_thin,
        json!([
            { "id": 3, "metrics": { "loss": 1.0, "speed": 1.0 } },
            { "id": 4, "metrics": { "loss": 20.0, "speed": 100.0 } },
            { "id": 5, "metrics": { "loss": 9.0, "speed": 12.0 } },
        ])
    );
    assert_eq!(
        read(&swarm.work(1, "before_thin_entries")),
        "3\n4\n5\nfrontier.json\n"
    );

    let final_raw = read(&swarm.run.join("frontier/frontier.json"));
    assert!(
        !final_raw.contains("SECRET_NOTE") && !final_raw.contains("notes"),
        "{final_raw}"
    );
    let final_frontier: Value = serde_json::from_str(&final_raw).expect("final_frontier");
    assert_eq!(
        final_frontier,
        json!([
            { "id": 3, "metrics": { "loss": 1.0, "speed": 1.0 } },
            { "id": 4, "metrics": { "loss": 20.0, "speed": 100.0 } },
            { "id": 6, "metrics": { "loss": 8.2, "speed": 14.0 } },
        ])
    );
    assert_eq!(
        read(&swarm.work(1, "final_entries")),
        "3\n4\n6\nfrontier.json\n"
    );
    assert!(swarm.run.join("frontier/6/answer").is_file());
    assert!(!swarm.run.join("frontier/1").exists());
    assert!(!swarm.run.join("frontier/2").exists());
    assert!(!swarm.run.join("frontier/5").exists());

    let cap_one = Swarm::new(&[r#"
printf '%s\n' '{"valid":true,"metrics":{"loss":1.0,"speed":10.0},"notes":"first"}' > answer
n1=$(submit answer)
await judged "$n1"
printf '%s\n' '{"valid":true,"metrics":{"loss":10.0,"speed":100.0},"notes":"second"}' > answer
n2=$(submit answer)
await judged "$n2"
exit 1
"#])
    .judge_json(json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "pareto-frontier",
            "metrics": { "loss": "lower", "speed": "higher" },
            "max_entries": 1
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    cap_one.ended("agents_ended");
    let cap_one_frontier: Value =
        serde_json::from_str(&read(&cap_one.run.join("frontier/frontier.json")))
            .expect("cap_one frontier.json");
    assert_eq!(
        cap_one_frontier,
        json!([{ "id": 1, "metrics": { "loss": 1.0, "speed": 10.0 } }])
    );
    assert!(cap_one.run.join("frontier/1/answer").is_file());
    assert!(!cap_one.run.join("frontier/2").exists());
}

#[test]
fn bwrap_sandbox_and_cognitive_hygiene_across_batons_and_isolated_mode() {
    let catalog_swarm = Swarm::new(&[
        r#"
ls "$SMENOS_RUN" | sort > seen_run
test ! -e "$SMENOS_RUN/config.json" || echo "LEAK_CONFIG" >> leaks
test ! -e "$SMENOS_RUN/results" || echo "LEAK_RESULTS" >> leaks
test ! -e "$SMENOS_RUN/results-meta" || echo "LEAK_META" >> leaks
test ! -e "$SMENOS_RUN/shared" || echo "LEAK_SHARED" >> leaks
if touch "$SMENOS_RUN/catalog/ro_probe" 2>/dev/null; then
    echo "WRITABLE_BATON" >> leaks
fi
cp "$SMENOS_RUN/catalog/catalog.json" initial_catalog.json
printf '%s\n' '{"valid":true,"dedup_key":"bug/alpha","tags":{"severity":"high"},"notes":"JUDGE_PROSE_SECRET_ALPHA"}' > poc.txt
n1=$(submit poc.txt)
await judged "$n1"
printf '%s\n' '{"valid":true,"dedup_key":"bug/beta","notes":"JUDGE_PROSE_SECRET_BETA"}' > poc.txt
n2=$(submit poc.txt)
await judged "$n2"
cat "$session"/inbox/*-result-1.md > inbox1
results > listing
exit 1
"#,
        r#"
has_two() { [ "$(ls "$SMENOS_RUN/catalog" | wc -l)" -eq 3 ]; }
await has_two
cp "$SMENOS_RUN/catalog/catalog.json" peer_catalog.json
results > peer_listing
exit 1
"#,
    ])
    .with("sandbox", json!("bwrap"))
    .with(
        "agents",
        json!([
            { "name": "auditor", "count": 1 },
            { "name": "reviewer", "count": 1 },
        ]),
    )
    .judge_json(json!({
        "sandbox": "none",
        "command": "cat poc.txt",
        "objective": { "kind": "catalog" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    catalog_swarm.ended("agents_ended");

    assert!(!catalog_swarm.work(1, "leaks").exists());
    assert_eq!(
        read(&catalog_swarm.work(1, "seen_run")),
        "agents\nbin\ncatalog\nsubmit\n"
    );
    let task1 = read(&catalog_swarm.run.join("agents/1/task.md"));
    assert!(!task1.contains("You are agent"), "{task1}");
    assert!(!task1.contains("role:"), "{task1}");
    assert!(
        task1.contains("The current catalog of accepted findings (catalog.json) and entry directories (<id>/) are read-only in"),
        "{task1}"
    );
    let cat_raw = read(&catalog_swarm.run.join("catalog/catalog.json"));
    assert!(
        !cat_raw.contains("JUDGE_PROSE_SECRET") && !cat_raw.contains("notes"),
        "{cat_raw}"
    );
    let cat_json: Value = serde_json::from_str(&cat_raw).expect("catalog.json");
    assert_eq!(
        cat_json,
        json!([
            { "id": 1, "dedup_key": "bug/alpha", "tags": { "severity": "high" } },
            { "id": 2, "dedup_key": "bug/beta" },
        ])
    );
    assert!(catalog_swarm.run.join("catalog/1/poc.txt").is_file());
    assert!(catalog_swarm.run.join("catalog/2/poc.txt").is_file());
    assert_eq!(catalog_swarm.events_named("catalog").len(), 2);
    assert!(catalog_swarm.events_named("collection").is_empty());

    let inbox1 = read(&catalog_swarm.work(1, "inbox1"));
    assert!(inbox1.contains("JUDGE_PROSE_SECRET_ALPHA"), "{inbox1}");
    let listing1 = read(&catalog_swarm.work(1, "listing"));
    assert_eq!(
        listing1,
        "number\tverdict\tdedup_key\ttags\tnotes\n\
         2\tvalid\tbug/beta\t-\t\"JUDGE_PROSE_SECRET_BETA\"\n\
         1\tvalid\tbug/alpha\tseverity=high\t\"JUDGE_PROSE_SECRET_ALPHA\"\n"
    );
    let peer_listing = read(&catalog_swarm.work(2, "peer_listing"));
    assert_eq!(peer_listing, "number\tverdict\tdedup_key\ttags\tnotes\n");

    let isolated_swarm = Swarm::new(&[r#"
ls "$SMENOS_RUN" | sort > seen_run
echo 4 > answer
n=$(submit answer)
await judged "$n"
exit 1
"#])
    .with("sandbox", json!("bwrap"))
    .with("isolated", json!(true))
    .judge_json(json!({
        "sandbox": "none",
        "command": JUDGE,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    isolated_swarm.ended("agents_ended");
    assert_eq!(
        read(&isolated_swarm.work(1, "seen_run")),
        "agents\nbin\nsubmit\n"
    );
    let iso_task = read(&isolated_swarm.run.join("agents/1/task.md"));
    assert!(!iso_task.contains("read-only in"), "{iso_task}");
    let host_rec: Value =
        serde_json::from_str(&read(&isolated_swarm.run.join("record/record.json")))
            .expect("host record.json");
    assert_eq!(host_rec, json!({ "id": 1, "measure": 4.0 }));

    let flip_err = isolated_swarm
        .with("isolated", json!(false))
        .refuses("continue", &[]);
    assert!(flip_err.contains("isolated"), "{flip_err}");
}

#[test]
fn judge_json_defaults_to_bwrap_catalog_tags_sort_lexicographically_and_prior_error_is_clean() {
    let default_bwrap = Swarm::new(&[r#"
echo 1 > answer
n=$(submit answer) || exit 2
await judged "$n"
exit 1
"#])
    .judge_json(json!({
        "command": r#"python3 - <<'PY'
import json, os
pkg = os.environ.get("PACKAGE")
run_env = os.environ.get("SMENOS_RUN")
writable = True
try:
    with open("/package/probe", "w") as f:
        f.write("x")
except OSError:
    writable = False
ok = (pkg == "/package") and (run_env is None) and (not writable)
print(json.dumps({"valid": ok, "measure": 1.0 if ok else 99.0, "notes": f"pkg={pkg} run={run_env} writable={writable}"}))
PY"#,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    default_bwrap.ended("agents_ended");
    let r1 = default_bwrap.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "{r1}");
    assert!(!default_bwrap.run.join("parts").exists());

    let mut events = default_bwrap.events();
    let start_obj = events[0].as_object_mut().expect("start event object");
    start_obj.remove("sandbox");
    let rewritten = events
        .iter()
        .map(|ev| format!("{}\n", ev))
        .collect::<String>();
    std::fs::write(default_bwrap.run.join("journal.jsonl"), rewritten).expect("rewrite journal");
    let prior_err = default_bwrap.refuses("continue", &[]);
    assert!(prior_err.contains("missing field `sandbox`"), "{prior_err}");
    assert!(
        !prior_err.contains("earlier swarm"),
        "pre-v0.1 message remnant must be removed: {prior_err}"
    );

    let tag_swarm = Swarm::new(&[r#"
printf '%s\n' '{"valid":true,"dedup_key":"auth/bypass","tags":{"severity":"high","area":"auth","category":"crypto"},"notes":"ok"}' > answer
n=$(submit answer) || exit 2
await judged "$n"
exit 1
"#])
    .judge_collection();
    tag_swarm.ended("agents_ended");
    let tag_status = tag_swarm.status();
    assert!(
        tag_status.contains("findings\t1 (area: auth=1; category: crypto=1; severity: high=1)\n"),
        "{tag_status}"
    );
}
