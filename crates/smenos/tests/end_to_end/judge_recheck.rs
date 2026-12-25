use super::*;

#[test]
fn judge_recheck_validation_and_stateful_concurrency_guard() {
    for (name, recheck, expected) in [
        (
            "empty-command",
            json!({
                "command": "   \n ",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            }),
            "recheck.command",
        ),
        (
            "zero-time",
            json!({
                "command": "cat \"$SMENOS_JUDGMENT\"",
                "time_limit_seconds": 0,
                "memory_bytes": 67108864,
            }),
            "recheck",
        ),
        (
            "zero-memory",
            json!({
                "command": "cat \"$SMENOS_JUDGMENT\"",
                "time_limit_seconds": 10,
                "memory_bytes": 0,
            }),
            "recheck",
        ),
        (
            "unknown-field",
            json!({
                "command": "cat \"$SMENOS_JUDGMENT\"",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
                "sandbox": "bwrap",
            }),
            "unknown field",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).judge_json(json!({
            "sandbox": "none",
            "command": JUDGE,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
            "recheck": recheck,
        }));
        let err = swarm.refused();
        assert!(err.contains(expected), "{name}: {err}");
    }

    let stateful_config = Swarm::new(&["exit 1"])
        .with("judge_concurrency", json!(2))
        .judge_json(json!({
            "command": r#"echo '{"valid":true,"measure":1,"notes":"ok"}'"#,
            "sandbox": "bwrap",
            "mount_results": true,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }));
    let err = stateful_config.refused();
    assert!(
        err.contains("judge_concurrency")
            && err.contains("mount_results")
            && err.contains("recheck"),
        "{err}"
    );

    let gated_bwrap_judge = r#"touch started
until [ -e "$PACKAGE/open-1" ]; do sleep 0.02; done
echo '{"valid":true,"measure":1,"notes":"ok"}'"#;
    let mut live_stateful = Swarm::new(&[r#"
echo 1 > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .with("judge_concurrency", json!(1))
    .judge_json(json!({
        "command": gated_bwrap_judge,
        "sandbox": "bwrap",
        "mount_results": true,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    let child = live_stateful.spawn();
    wait_for("bwrap stateful judge started", || {
        live_stateful.run.join("judge/1/work/started").exists()
    });
    let extend_bad = live_stateful
        .command("extend")
        .args(["--judge-concurrency", "2"])
        .output()
        .expect("run extend with concurrency 2");
    assert_eq!(extend_bad.status.code(), Some(1));
    let extend_err = String::from_utf8_lossy(&extend_bad.stderr);
    assert!(
        extend_err.contains("judge_concurrency")
            && extend_err.contains("mount_results")
            && extend_err.contains("recheck"),
        "{extend_err}"
    );
    let extend_ok = live_stateful
        .command("extend")
        .args(["--judge-concurrency", "1"])
        .output()
        .expect("run extend with concurrency 1");
    assert!(
        extend_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&extend_ok.stderr)
    );
    std::fs::write(live_stateful.package.join("open-1"), "").expect("open gate");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(live_stateful.end()["reason"], "agents_ended");

    live_stateful.config["judge_concurrency"] = json!(2);
    let continue_err = live_stateful.refuses("continue", &[]);
    assert!(
        continue_err.contains("judge_concurrency") && continue_err.contains("recheck"),
        "{continue_err}"
    );
    let drain_err = live_stateful.refuses("drain", &[]);
    assert!(
        drain_err.contains("judge_concurrency") && drain_err.contains("recheck"),
        "{drain_err}"
    );

    let stateless = Swarm::new(&[r#"
echo 1 > answer; submit answer > /dev/null
await test -e "$SMENOS_RUN/judge/1/work/started"
echo 2 > answer; submit answer > /dev/null
await judged 2
exit 1"#])
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "command": gated_bwrap_judge,
        "sandbox": "bwrap",
        "mount_results": false,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    let child = stateless.spawn();
    wait_for("stateless bwrap judge started", || {
        stateless.run.join("judge/1/work/started").exists()
    });
    let extend_stateless = stateless
        .command("extend")
        .args(["--judge-concurrency", "3"])
        .output()
        .expect("extend stateless concurrency");
    assert!(
        extend_stateless.status.success(),
        "{}",
        String::from_utf8_lossy(&extend_stateless.stderr)
    );
    std::fs::write(stateless.package.join("open-1"), "").expect("open stateless gate");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stateless.end()["reason"], "agents_ended");
    assert_judge_dir_empty(&stateless);
}

#[test]
fn judge_recheck_parallel_execution_clean_skip_and_arrival_ordered_commit_with_delta() {
    let judge_cmd = r#"set -f; set -- $(cat answer)
gate=$1
measure=$2
withdraws=$3
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
touch "$PACKAGE/done-$gate"
echo "{\"valid\":true,\"measure\":$measure,\"notes\":\"prelim-$gate\",\"withdraws\":$withdraws}""#;

    let recheck_cmd = r#"python3 - <<'PY'
import json, os, shutil
sub = os.environ["SMENOS_SUBMISSION"]
pkg = os.environ["PACKAGE"]
with open(os.path.join(pkg, "recheck_log"), "a") as f:
    f.write(f"{sub}\n")
shutil.copyfile(os.environ["SMENOS_JUDGMENT"], os.path.join(pkg, f"judgment-{sub}.json"))
shutil.copyfile(os.environ["SMENOS_COMMIT_DELTA"], os.path.join(pkg, f"delta-{sub}.json"))
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
j["notes"] = j["notes"] + ":rechecked"
print(json.dumps(j))
PY"#;

    let swarm = Swarm::new(&[r#"
echo 'g1 10 [0]' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g1"
echo 'g2 20 []' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g2"
echo 'g3 30 []' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g3"
echo 'g4 40 []' > answer; submit answer > /dev/null
await judged 4
exit 1"#])
    .starting_record("g0 100 []\n")
    .with("judge_concurrency", json!(3))
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": recheck_cmd,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));

    std::fs::write(swarm.package.join("open-g0"), "").expect("open g0");
    let child = swarm.spawn();
    wait_for("first three judges running in parallel", || {
        swarm.package.join("started-g1").exists()
            && swarm.package.join("started-g2").exists()
            && swarm.package.join("started-g3").exists()
    });
    assert!(
        !swarm.package.join("started-g4").exists(),
        "sub 4 should wait for one of the 3 slots"
    );

    std::fs::write(swarm.package.join("open-g2"), "").expect("open g2");
    std::fs::write(swarm.package.join("open-g3"), "").expect("open g3");
    wait_for("sub 2 and sub 3 finished and sub 4 took freed slot", || {
        swarm.package.join("done-g2").exists()
            && swarm.package.join("done-g3").exists()
            && swarm.package.join("started-g4").exists()
    });
    assert!(
        !swarm.run.join("results/1/2.json").exists()
            && !swarm.run.join("results/1/3.json").exists(),
        "completed later submissions must buffer in ready until sub 1 commits"
    );

    std::fs::write(swarm.package.join("open-g4"), "").expect("open g4");
    wait_for("sub 4 done before sub 1 opens", || {
        swarm.package.join("done-g4").exists()
    });
    assert!(!swarm.run.join("results/1/4.json").exists());

    std::fs::write(swarm.package.join("open-g1"), "").expect("open g1");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert_judge_dir_empty(&swarm);

    let result_order: Vec<u64> = swarm
        .events_named("result")
        .iter()
        .map(|event| event["number"].as_u64().expect("result number"))
        .collect();
    assert_eq!(result_order, vec![0, 1, 2, 3, 4]);

    let recheck_events: Vec<(u64, u64, u64)> = swarm
        .events_named("recheck")
        .iter()
        .map(|event| {
            (
                event["number"].as_u64().expect("number"),
                event["snapshot_version"]
                    .as_u64()
                    .expect("snapshot_version"),
                event["current_version"].as_u64().expect("current_version"),
            )
        })
        .collect();
    assert_eq!(recheck_events, vec![(2, 1, 2), (3, 1, 3), (4, 1, 4)]);
    assert_eq!(read(&swarm.package.join("recheck_log")), "2\n3\n4\n");

    assert_eq!(swarm.result("package", 0)["verdict"], "withdrawn");
    assert_eq!(swarm.result("package", 0)["withdrawn_by"], 1);
    assert_eq!(swarm.result("1", 1)["notes"], "prelim-g1");
    assert_eq!(swarm.result("1", 2)["notes"], "prelim-g2:rechecked");
    assert_eq!(swarm.result("1", 3)["notes"], "prelim-g3:rechecked");
    assert_eq!(swarm.result("1", 4)["notes"], "prelim-g4:rechecked");

    let j2: Value =
        serde_json::from_str(&read(&swarm.package.join("judgment-2.json"))).expect("judgment 2");
    assert_eq!(
        j2,
        json!({"valid": true, "measure": 20.0, "notes": "prelim-g2", "withdraws": []})
    );
    let d2: Value =
        serde_json::from_str(&read(&swarm.package.join("delta-2.json"))).expect("delta 2");
    assert_eq!(d2["snapshot_version"], 1);
    assert_eq!(d2["current_version"], 2);
    let d2_committed: Vec<u64> = d2["committed"]
        .as_array()
        .expect("committed array")
        .iter()
        .map(|entry| entry["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(d2_committed, vec![1]);
    assert_eq!(d2["withdrawn"], json!([{"number": 0, "withdrawn_by": 1}]));

    let d4: Value =
        serde_json::from_str(&read(&swarm.package.join("delta-4.json"))).expect("delta 4");
    assert_eq!(d4["snapshot_version"], 1);
    assert_eq!(d4["current_version"], 4);
    let d4_committed: Vec<u64> = d4["committed"]
        .as_array()
        .expect("committed array")
        .iter()
        .map(|entry| entry["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(d4_committed, vec![1, 2, 3]);
    assert_eq!(d4["withdrawn"], json!([{"number": 0, "withdrawn_by": 1}]));

    let serial_swarm = Swarm::new(&[r#"
echo 's1 10 []' > answer; submit answer > /dev/null
await judged 1
echo 's2 20 []' > answer; submit answer > /dev/null
await judged 2
exit 1"#])
    .with("judge_concurrency", json!(1))
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": recheck_cmd,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(serial_swarm.package.join("open-s1"), "").expect("open s1");
    std::fs::write(serial_swarm.package.join("open-s2"), "").expect("open s2");
    serial_swarm.ended("agents_ended");
    assert!(serial_swarm.events_named("recheck").is_empty());
    assert!(!serial_swarm.package.join("recheck_log").exists());
    assert_judge_dir_empty(&serial_swarm);
}

#[test]
fn judge_recheck_resolves_all_four_e1_conflict_classes() {
    let swarm_a = Swarm::new(&[r#"
printf 'hold g1 {"valid":true,"dedup_key":"vuln/reentrancy","notes":"sub1"}\n' > answer
submit answer > /dev/null
await test -e "$PACKAGE/started-g1"
printf 'hold g2 {"valid":true,"dedup_key":"vuln/reentrancy","notes":"sub2"}\n' > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": { "kind": "catalog" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": "cat \"$SMENOS_JUDGMENT\"",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    let child_a = swarm_a.spawn();
    wait_for("class A both started", || {
        swarm_a.package.join("started-g1").exists() && swarm_a.package.join("started-g2").exists()
    });
    std::fs::write(swarm_a.package.join("open-g2"), "").expect("open g2 first");
    wait_for("class A sub 2 still buffered before sub 1 opens", || {
        !swarm_a.run.join("judge/2/work").exists()
    });
    std::fs::write(swarm_a.package.join("open-g1"), "").expect("open g1");
    let out_a = finished(child_a);
    assert!(
        out_a.status.success(),
        "{}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert_eq!(swarm_a.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_a.result("1", 1)["dedup_key"], "vuln/reentrancy");
    assert_eq!(swarm_a.result("1", 2)["verdict"], "invalid");
    assert_eq!(swarm_a.result("1", 2)["failure_reason"], "duplicate_key");
    assert!(
        swarm_a.result("1", 2)["notes"]
            .as_str()
            .expect("notes")
            .contains("R-1")
    );
    assert_judge_dir_empty(&swarm_a);

    let recheck_b = r#"python3 - <<'PY'
import json, os
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
with open(os.environ["SMENOS_COMMIT_DELTA"]) as f:
    delta = json.load(f)
my_cause = j.get("tags", {}).get("root_cause")
for committed in delta["committed"]:
    if committed.get("verdict") == "valid":
        other_cause = committed.get("tags", {}).get("root_cause")
        if my_cause and other_cause == my_cause:
            print(json.dumps({
                "valid": False,
                "notes": f"semantic duplicate of R-{committed['number']} ({my_cause})",
            }))
            raise SystemExit(0)
print(json.dumps(j))
PY"#;
    let swarm_b = Swarm::new(&[r#"
printf 'hold g1 {"valid":true,"dedup_key":"vault/bug-a","tags":{"root_cause":"rounding"},"notes":"sub1"}\n' > answer
submit answer > /dev/null
await test -e "$PACKAGE/started-g1"
printf 'hold g2 {"valid":true,"dedup_key":"vault/bug-b","tags":{"root_cause":"rounding"},"notes":"sub2"}\n' > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": { "kind": "catalog" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": recheck_b,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    let child_b = swarm_b.spawn();
    wait_for("class B both started", || {
        swarm_b.package.join("started-g1").exists() && swarm_b.package.join("started-g2").exists()
    });
    std::fs::write(swarm_b.package.join("open-g2"), "").expect("open g2 first");
    wait_for("class B sub 2 moved to ready", || {
        !swarm_b.run.join("judge/2/work").exists()
    });
    std::fs::write(swarm_b.package.join("open-g1"), "").expect("open g1");
    let out_b = finished(child_b);
    assert!(
        out_b.status.success(),
        "{}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    assert_eq!(swarm_b.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_b.result("1", 2)["verdict"], "invalid");
    assert_eq!(swarm_b.result("1", 2)["failure_reason"], "rejected");
    assert!(
        swarm_b.result("1", 2)["notes"]
            .as_str()
            .expect("notes")
            .contains("semantic duplicate of R-1")
    );
    assert_judge_dir_empty(&swarm_b);

    let judge_c = r#"set -f; set -- $(cat answer)
gate=$1
kind=$2
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
echo "mutated-by-judge" > answer
case "$kind" in
  base) echo '{"valid":true,"measure":100,"notes":"starting base"}' ;;
  withdraw0) echo '{"valid":true,"measure":10,"notes":"withdraws 0","withdraws":[0]}' ;;
  cites0) echo '{"valid":true,"measure":5,"notes":"built on R-0"}' ;;
esac"#;
    let recheck_c = r#"python3 - <<'PY'
import json, os
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
with open(os.environ["SMENOS_COMMIT_DELTA"]) as f:
    delta = json.load(f)
withdrawn = {entry["number"]: entry["withdrawn_by"] for entry in delta["withdrawn"]}
content = open("answer").read().strip()
assert content != "mutated-by-judge", "recheck must receive original unmutated files"
parts = content.split()
kind = parts[1]
if kind == "cites0" and 0 in withdrawn:
    print(json.dumps({
        "valid": False,
        "notes": f"stale base R-0 withdrawn by R-{withdrawn[0]}",
    }))
    raise SystemExit(0)
j["withdraws"] = [n for n in j.get("withdraws", []) if n not in withdrawn]
print(json.dumps(j))
PY"#;
    let swarm_c = Swarm::new(&[r#"
echo 'g1 withdraw0' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g1"
echo 'g2 withdraw0' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g2"
echo 'g3 cites0' > answer; submit answer > /dev/null
await judged 3
exit 1"#])
    .starting_record("g0 base\n")
    .with("judge_concurrency", json!(3))
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_c,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": recheck_c,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(swarm_c.package.join("open-g0"), "").expect("open g0");
    let child_c = swarm_c.spawn();
    wait_for("class C all 3 started", || {
        swarm_c.package.join("started-g1").exists()
            && swarm_c.package.join("started-g2").exists()
            && swarm_c.package.join("started-g3").exists()
    });
    std::fs::write(swarm_c.package.join("open-g2"), "").expect("open g2");
    std::fs::write(swarm_c.package.join("open-g3"), "").expect("open g3");
    wait_for("class C sub 2 and 3 in ready", || {
        !swarm_c.run.join("judge/2/work").exists() && !swarm_c.run.join("judge/3/work").exists()
    });
    std::fs::write(swarm_c.package.join("open-g1"), "").expect("open g1");
    let out_c = finished(child_c);
    assert!(
        out_c.status.success(),
        "{}",
        String::from_utf8_lossy(&out_c.stderr)
    );
    assert_eq!(swarm_c.result("package", 0)["verdict"], "withdrawn");
    assert_eq!(swarm_c.result("package", 0)["withdrawn_by"], 1);
    assert_eq!(swarm_c.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_c.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm_c.result("1", 3)["verdict"], "invalid");
    assert_eq!(swarm_c.result("1", 3)["failure_reason"], "rejected");
    assert!(
        swarm_c.result("1", 3)["notes"]
            .as_str()
            .expect("notes")
            .contains("stale base R-0 withdrawn by R-1")
    );
    assert_judge_dir_empty(&swarm_c);

    let recheck_d = r#"python3 - <<'PY'
import json, os
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
with open(os.environ["SMENOS_COMMIT_DELTA"]) as f:
    delta = json.load(f)
mine = j["metrics"]
for committed in delta["committed"]:
    if committed.get("verdict") != "valid":
        continue
    other = committed["metrics"]
    if other["gap"] <= mine["gap"] and other["work"] <= mine["work"]:
        print(json.dumps({
            "valid": False,
            "notes": f"does not strictly advance prior R-{committed['number']}",
        }))
        raise SystemExit(0)
print(json.dumps(j))
PY"#;
    let swarm_d = Swarm::new(&[r#"
printf 'hold g1 {"valid":true,"metrics":{"gap":2,"work":5},"notes":"strong"}\n' > answer
submit answer > /dev/null
await test -e "$PACKAGE/started-g1"
printf 'hold g2 {"valid":true,"metrics":{"gap":4,"work":10},"notes":"weaker"}\n' > answer
submit answer > /dev/null
await test -e "$PACKAGE/started-g2"
printf 'hold g3 {"valid":true,"metrics":{"gap":2,"work":5},"notes":"tie"}\n' > answer
submit answer > /dev/null
await judged 3
exit 1"#])
    .with("judge_concurrency", json!(3))
    .judge_json(json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "pareto-frontier",
            "metrics": {"gap": "lower", "work": "lower"},
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": recheck_d,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    let child_d = swarm_d.spawn();
    wait_for("class D all 3 started", || {
        swarm_d.package.join("started-g1").exists()
            && swarm_d.package.join("started-g2").exists()
            && swarm_d.package.join("started-g3").exists()
    });
    std::fs::write(swarm_d.package.join("open-g2"), "").expect("open g2");
    std::fs::write(swarm_d.package.join("open-g3"), "").expect("open g3");
    wait_for("class D sub 2 and 3 in ready", || {
        !swarm_d.run.join("judge/2/work").exists() && !swarm_d.run.join("judge/3/work").exists()
    });
    std::fs::write(swarm_d.package.join("open-g1"), "").expect("open g1");
    let out_d = finished(child_d);
    assert!(
        out_d.status.success(),
        "{}",
        String::from_utf8_lossy(&out_d.stderr)
    );
    assert_eq!(swarm_d.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_d.result("1", 2)["verdict"], "invalid");
    assert_eq!(swarm_d.result("1", 2)["failure_reason"], "rejected");
    assert_eq!(swarm_d.result("1", 3)["verdict"], "invalid");
    assert_eq!(swarm_d.result("1", 3)["failure_reason"], "rejected");
    assert_judge_dir_empty(&swarm_d);
}

#[test]
fn judge_recheck_bwrap_sandbox_and_isolation() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock judge proxy upstream");
    let port = listener.local_addr().expect("mock addr").port();
    let seen_auth = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let seen_auth_bg = Arc::clone(&seen_auth);
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let seen_auth_bg = Arc::clone(&seen_auth_bg);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    return;
                }
                let mut content_length = 0usize;
                let mut auth_hdr = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("authorization") {
                            auth_hdr = Some(v.trim().to_owned());
                        }
                    }
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                seen_auth_bg.lock().expect("lock auth").push(auth_hdr);
                let payload = r#"{"ok":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });

    let judge_cmd = r#"orig=$(cat answer)
touch started
if [ "$SMENOS_SUBMISSION" = "1" ]; then
  until [ -e "$PACKAGE/open-1" ]; do sleep 0.02; done
fi
echo "mutated-in-judge" > answer
echo "{\"valid\":true,\"measure\":$orig,\"notes\":\"prelim-$SMENOS_SUBMISSION\"}""#;

    let recheck_cmd = r#"python3 - <<'PY'
import json, os, socket

orig = open("answer").read().strip()
assert orig == "20", f"expected unmutated submission file 20, got {orig!r}"
assert "SMENOS_RUN" not in os.environ, "SMENOS_RUN must be unset in bwrap"

j_path = os.environ["SMENOS_JUDGMENT"]
d_path = os.environ["SMENOS_COMMIT_DELTA"]
results_dir = os.environ["SMENOS_RESULTS"]
proxy_sock = os.environ["SMENOS_PROXY_SOCKET"]

assert j_path == "/run/smenos-recheck/judgment.json", j_path
assert d_path == "/run/smenos-recheck/delta.json", d_path
assert results_dir == "/results", results_dir
assert proxy_sock == "/run/smenos-proxy/default.sock", proxy_sock
assert os.environ["SMENOS_PROXY_SOCKET_DEFAULT"] == "/run/smenos-proxy/default.sock"
assert json.loads(os.environ["SMENOS_PROXY_SOCKETS"]) == {"default": "/run/smenos-proxy/default.sock"}

for ro_path in [j_path, d_path, os.path.join(results_dir, "1", "1.json")]:
    try:
        with open(ro_path, "a") as f:
            f.write("x")
        raise AssertionError(f"expected read-only mount for {ro_path}")
    except OSError:
        pass

with open(j_path) as f:
    j = json.load(f)
with open(d_path) as f:
    d = json.load(f)
assert j["measure"] == 20.0
assert [c["number"] for c in d["committed"]] == [1]

with open(os.path.join(results_dir, "1", "1.json")) as f:
    r1 = json.load(f)
assert r1["measure"] == 10.0

secret_paths = open("/package/secret_paths").read().splitlines()
for secret in secret_paths:
    assert not os.path.exists(secret), f"secret path visible inside bwrap recheck: {secret}"

sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.connect(proxy_sock)
body = b'{"model":"test","messages":[]}'
req = (
    b"POST /chat/completions HTTP/1.1\r\n"
    b"Host: localhost\r\n"
    b"Content-Type: application/json\r\n"
    + f"Content-Length: {len(body)}\r\n\r\n".encode()
    + body
)
sock.sendall(req)
resp = b""
while True:
    chunk = sock.recv(4096)
    if not chunk:
        break
    resp += chunk
sock.close()
assert b'{"ok":true}' in resp, resp

j["notes"] = "bwrap-recheck-verified"
print(json.dumps(j))
PY"#;

    let swarm = Swarm::new(&[r#"
echo 10 > answer; submit answer > /dev/null
await test -e "$SMENOS_RUN/judge/1/work/started"
echo 20 > answer; submit answer > /dev/null
await judged 2
exit 1"#]);
    let judge_auth = swarm.add_account("openrouter", r#"{"api_key":"sk-recheck-secret"}"#);
    std::fs::write(
        swarm.package.join("secret_paths"),
        format!(
            "{}\n{}\n{}\n",
            swarm.run.join("config.json").display(),
            swarm.run.join("journal.jsonl").display(),
            judge_auth.display()
        ),
    )
    .expect("write secret paths");

    let swarm = swarm
        .with("judge_concurrency", json!(2))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": format!("http://127.0.0.1:{port}/v1"),
                    "account": "openrouter",
                },
            }),
        )
        .judge_json(json!({
            "command": judge_cmd,
            "sandbox": "bwrap",
            "mount_results": true,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
            "recheck": {
                "command": recheck_cmd,
                "time_limit_seconds": 30,
                "memory_bytes": 134217728,
            },
        }));

    let child = swarm.spawn();
    wait_for("sub 1 started and sub 2 buffered in ready", || {
        swarm.run.join("judge/1/work/started").exists()
            && swarm.run.join("judge/2").is_dir()
            && !swarm.run.join("judge/2/work").exists()
    });
    std::fs::write(swarm.package.join("open-1"), "").expect("open sub 1");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["notes"], "bwrap-recheck-verified");
    assert_eq!(
        seen_auth.lock().expect("lock seen auth").as_slice(),
        &[Some("Bearer sk-recheck-secret".to_owned())]
    );
    assert_judge_dir_empty(&swarm);
}

#[test]
fn judge_recheck_lifecycle_invalid_skip_and_usage_limit_resume() {
    let skip_judge = r#"val=$(cat answer)
case "$val" in
  hold1)
    touch "$PACKAGE/started-1"
    until [ -e "$PACKAGE/open-1" ]; do sleep 0.02; done
    echo '{"valid":true,"measure":10,"notes":"sub1","withdraws":[0]}'
    ;;
  bad-sub)
    touch "$PACKAGE/started-2"
    echo '{"valid":false,"failure_reason":"invalid_submission","notes":"bad format"}'
    ;;
  refusal)
    touch "$PACKAGE/started-3"
    echo '{"valid":false,"failure_reason":"judge_refusal","notes":"refused"}'
    ;;
  rejected-sub)
    touch "$PACKAGE/started-4"
    echo '{"valid":false,"notes":"did not meet target"}'
    ;;
  good)
    echo '{"valid":true,"measure":20,"notes":"sub5"}'
    ;;
esac"#;
    let skip_recheck = r#"python3 - <<'PY'
import json, os
sub = os.environ["SMENOS_SUBMISSION"]
pkg = os.environ["PACKAGE"]
with open(os.path.join(pkg, "rechecked"), "a") as f:
    f.write(f"{sub}\n")
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
assert j["valid"], j
j["notes"] = j["notes"] + ":rechecked"
print(json.dumps(j))
PY"#;
    let skip_swarm = Swarm::new(&[r#"
echo hold1 > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-1"
echo bad-sub > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-2"
echo refusal > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-3"
echo rejected-sub > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-4"
echo good > answer; submit answer > /dev/null
await judged 5
exit 1"#])
    .starting_record("good\n")
    .with("judge_concurrency", json!(5))
    .judge_json(json!({
        "sandbox": "none",
        "command": skip_judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": skip_recheck,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    let schild = skip_swarm.spawn();
    wait_for("sub 1 started and invalid subs finished", || {
        skip_swarm.package.join("started-1").exists()
            && !skip_swarm.run.join("judge/2").exists()
            && !skip_swarm.run.join("judge/3").exists()
            && !skip_swarm.run.join("judge/4").exists()
            && skip_swarm.run.join("judge/5").exists()
            && !skip_swarm.run.join("judge/5/work").exists()
    });
    assert!(
        !skip_swarm.run.join("results/1/2.json").exists()
            && !skip_swarm.run.join("results/1/3.json").exists()
            && !skip_swarm.run.join("results/1/4.json").exists(),
        "invalid failures must still wait for arrival order"
    );
    std::fs::write(skip_swarm.package.join("open-1"), "").expect("open sub 1");
    let sout = finished(schild);
    assert!(
        sout.status.success(),
        "{}",
        String::from_utf8_lossy(&sout.stderr)
    );
    let order: Vec<u64> = skip_swarm
        .events_named("result")
        .iter()
        .map(|e| e["number"].as_u64().expect("num"))
        .collect();
    assert_eq!(order, vec![0, 1, 2, 3, 4, 5]);
    assert_eq!(skip_swarm.result("package", 0)["verdict"], "withdrawn");
    assert_eq!(skip_swarm.result("package", 0)["withdrawn_by"], 1);
    assert_eq!(
        skip_swarm.result("1", 2)["failure_reason"],
        "invalid_submission"
    );
    assert_eq!(skip_swarm.result("1", 3)["failure_reason"], "judge_refusal");
    assert_eq!(skip_swarm.result("1", 4)["failure_reason"], "rejected");
    assert_eq!(skip_swarm.result("1", 4)["notes"], "did not meet target");
    assert_eq!(skip_swarm.result("1", 5)["verdict"], "valid");
    assert_eq!(skip_swarm.result("1", 5)["notes"], "sub5:rechecked");
    assert_eq!(read(&skip_swarm.package.join("rechecked")), "5\n");
    assert_judge_dir_empty(&skip_swarm);

    let limit_judge = r#"set -f; set -- $(cat answer)
gate=$1
measure=$2
if [ "$gate" = "bad" ]; then
  touch "$PACKAGE/finished-bad"
  echo '{"valid":false,"failure_reason":"invalid_submission","notes":"corrupt payload"}'
  exit 0
fi
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":$measure,\"notes\":\"ok\"}""#;
    let limit_recheck = r#"if [ -e "$PACKAGE/recheck-limit" ]; then
  echo "recheck quota exhausted" >&2
  exit 3
fi
echo "$SMENOS_SUBMISSION" >> "$PACKAGE/recheck-ok"
cat "$SMENOS_JUDGMENT""#;
    let limit_swarm = Swarm::new(&[r#"
echo 'g1 10' > answer; submit answer > /dev/null || exit 2
await test -e "$PACKAGE/started-g1"
echo 'g2 20' > answer; submit answer > /dev/null || exit 2
await test -e "$PACKAGE/started-g2"
echo 'g3 30' > answer; submit answer > /dev/null || exit 2
idle"#])
    .with("judge_concurrency", json!(3))
    .judge_json(json!({
        "sandbox": "none",
        "command": limit_judge,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": limit_recheck,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(limit_swarm.package.join("recheck-limit"), "").expect("arm recheck limit");
    let lchild = limit_swarm.spawn();
    wait_for("limit swarm all 3 judging", || {
        limit_swarm.package.join("started-g1").exists()
            && limit_swarm.package.join("started-g2").exists()
            && limit_swarm.package.join("started-g3").exists()
    });
    std::fs::write(limit_swarm.package.join("open-g2"), "").expect("open g2");
    std::fs::write(limit_swarm.package.join("open-g3"), "").expect("open g3");
    wait_for("sub 2 and sub 3 moved to ready", || {
        !limit_swarm.run.join("judge/2/work").exists()
            && !limit_swarm.run.join("judge/3/work").exists()
    });
    std::fs::write(limit_swarm.package.join("open-g1"), "").expect("open g1");
    let lout = finished(lchild);
    assert!(
        lout.status.success(),
        "{}",
        String::from_utf8_lossy(&lout.stderr)
    );
    let end = limit_swarm.end();
    assert_eq!(end["reason"], "judge_usage_limit");
    assert_eq!(end["submission"], 2);
    assert_eq!(end["output_last_line"], "recheck quota exhausted");
    assert_eq!(limit_swarm.result("1", 1)["verdict"], "valid");
    assert!(!limit_swarm.run.join("results/1/2.json").exists());
    assert!(!limit_swarm.run.join("results/1/3.json").exists());
    assert_judge_dir_empty(&limit_swarm);

    std::fs::remove_file(limit_swarm.package.join("recheck-limit")).expect("clear recheck limit");
    std::fs::remove_file(limit_swarm.run.join("results/1/3/answer"))
        .expect("remove sub 3 file to verify corrupt run dir rejection");
    let missing_files_err = limit_swarm.refuses("drain", &[]);
    assert!(
        missing_files_err.contains("holds no files"),
        "{missing_files_err}"
    );
    std::fs::write(limit_swarm.run.join("results/1/3/answer"), "bad 30\n")
        .expect("write invalid_submission sub 3 payload");
    std::fs::remove_file(limit_swarm.package.join("open-g2")).expect("close g2 for drain");
    std::fs::remove_file(limit_swarm.package.join("started-g2")).expect("clear started-g2");

    let drain_child = limit_swarm
        .command("drain")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn drain");
    wait_for("drain started sub 2 and finished sub 3 command", || {
        limit_swarm.package.join("started-g2").exists()
            && limit_swarm.package.join("finished-bad").exists()
            && !limit_swarm.run.join("judge/3").exists()
    });
    assert!(
        !limit_swarm.run.join("results/1/3.json").exists(),
        "invalid_submission sub 3 must wait behind in-flight sub 2 in arrival order"
    );
    std::fs::write(limit_swarm.package.join("open-g2"), "").expect("open g2 in drain");
    let drain_out = finished(drain_child);
    assert!(
        drain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain_out.stdout),
        "smenos: the run ended: drained\n"
    );
    let drained_order: Vec<u64> = limit_swarm
        .events_named("result")
        .iter()
        .map(|e| e["number"].as_u64().expect("num"))
        .collect();
    assert_eq!(drained_order, vec![1, 2, 3]);
    assert_eq!(limit_swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(limit_swarm.result("1", 3)["verdict"], "invalid");
    assert_eq!(
        limit_swarm.result("1", 3)["failure_reason"],
        "invalid_submission"
    );
    assert!(
        !limit_swarm.package.join("recheck-ok").exists(),
        "sub 2 clean snapshot and sub 3 invalid_submission must both skip recheck"
    );
    assert_judge_dir_empty(&limit_swarm);
}

#[test]
fn judge_recheck_errors_timeouts_bounded_drain_continue_and_lowest_limit_tie() {
    let err_judge = r#"set -f; set -- $(cat answer)
gate=$1
mode=$2
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":10,\"notes\":\"$mode\"}""#;
    let err_recheck = r#"python3 - <<'PY'
import json, os, sys, time
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
mode = j["notes"]
if mode == "timeout":
    time.sleep(10)
elif mode == "crash":
    print("recheck exploded", file=sys.stderr)
    sys.exit(9)
elif mode == "badjson":
    print("not-json-at-all")
    sys.exit(0)
elif mode == "refusal":
    print(json.dumps({"valid": False, "failure_reason": "judge_refusal", "notes": "recheck refused"}))
    sys.exit(0)
print(json.dumps(j))
PY"#;

    let err_swarm = Swarm::new(&[r#"
echo 'g1 ok' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g1"
echo 'g2 timeout' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g2"
echo 'g3 crash' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g3"
echo 'g4 badjson' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g4"
echo 'g5 refusal' > answer; submit answer > /dev/null
await judged 5
exit 1"#])
    .with("judge_concurrency", json!(5))
    .judge_json(json!({
        "sandbox": "none",
        "command": err_judge,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": err_recheck,
            "time_limit_seconds": 1,
            "memory_bytes": 67108864,
        },
    }));
    let echild = err_swarm.spawn();
    wait_for("all 5 error test subs started", || {
        (1..=5).all(|n| err_swarm.package.join(format!("started-g{n}")).exists())
    });
    for n in 2..=5 {
        std::fs::write(err_swarm.package.join(format!("open-g{n}")), "").expect("open later");
    }
    wait_for("subs 2..=5 moved to ready", || {
        (2..=5).all(|n| !err_swarm.run.join(format!("judge/{n}/work")).exists())
    });
    std::fs::write(err_swarm.package.join("open-g1"), "").expect("open g1");
    let eout = finished(echild);
    assert!(
        eout.status.success(),
        "{}",
        String::from_utf8_lossy(&eout.stderr)
    );
    assert_eq!(err_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(err_swarm.result("1", 2)["failure_reason"], "judge_timeout");
    assert!(
        err_swarm.result("1", 2)["notes"]
            .as_str()
            .expect("notes")
            .contains("recheck.time_limit_seconds")
    );
    assert_eq!(err_swarm.result("1", 3)["failure_reason"], "judge_error");
    assert!(
        err_swarm.result("1", 3)["notes"]
            .as_str()
            .expect("notes")
            .contains("recheck exploded")
    );
    assert_eq!(err_swarm.result("1", 4)["failure_reason"], "judge_error");
    assert_eq!(err_swarm.result("1", 5)["failure_reason"], "judge_refusal");
    assert_judge_dir_empty(&err_swarm);

    let tie_judge = r#"set -f; set -- $(cat answer)
gate=$1
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
if [ "$gate" = "g3" ] && [ -e "$PACKAGE/arm-limit" ]; then
  echo "command limit on 3" >&2
  exit 3
fi
echo "{\"valid\":true,\"measure\":10,\"notes\":\"$gate\"}""#;
    let tie_recheck = r#"touch "$PACKAGE/recheck-started-$SMENOS_SUBMISSION"
until [ -e "$PACKAGE/open-recheck-$SMENOS_SUBMISSION" ]; do sleep 0.02; done
if [ -e "$PACKAGE/arm-limit" ]; then
  echo "recheck limit on $SMENOS_SUBMISSION" >&2
  exit 3
fi
cat "$SMENOS_JUDGMENT""#;

    let tie_swarm = Swarm::new(&[r#"
if [ ! -e submitted ]; then
  touch submitted
  echo 'g1' > answer; submit answer > /dev/null
  await test -e "$PACKAGE/started-g1"
  echo 'g2' > answer; submit answer > /dev/null
  await test -e "$PACKAGE/started-g2"
  echo 'g3' > answer; submit answer > /dev/null
  await test -e "$PACKAGE/started-g3"
  echo 'g4' > answer; submit answer > /dev/null
  idle
fi
await judged 4
exit 1"#])
    .with("judge_concurrency", json!(3))
    .judge_json(json!({
        "sandbox": "none",
        "command": tie_judge,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": tie_recheck,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(tie_swarm.package.join("arm-limit"), "").expect("arm limit");
    let tchild = tie_swarm.spawn();
    wait_for("sub 1, 2, 3 started", || {
        tie_swarm.package.join("started-g1").exists()
            && tie_swarm.package.join("started-g2").exists()
            && tie_swarm.package.join("started-g3").exists()
    });
    std::fs::write(tie_swarm.package.join("open-g2"), "").expect("open g2");
    wait_for("sub 2 in ready", || {
        !tie_swarm.run.join("judge/2/work").exists()
    });
    std::fs::write(tie_swarm.package.join("open-g1"), "").expect("open g1");
    wait_for("sub 2 entered recheck while sub 3 still in command", || {
        tie_swarm.package.join("recheck-started-2").exists()
            && tie_swarm.run.join("judge/3/work").exists()
    });
    std::fs::write(tie_swarm.package.join("open-recheck-2"), "").expect("release recheck 2");
    let tout = finished(tchild);
    assert!(
        tout.status.success(),
        "{}",
        String::from_utf8_lossy(&tout.stderr)
    );
    let tend = tie_swarm.end();
    assert_eq!(tend["reason"], "judge_usage_limit");
    assert_eq!(tend["submission"], 2);
    assert_eq!(tend["output_last_line"], "recheck limit on 2");
    assert_eq!(tie_swarm.result("1", 1)["verdict"], "valid");
    assert!(!tie_swarm.run.join("results/1/2.json").exists());
    assert!(!tie_swarm.run.join("results/1/3.json").exists());
    assert!(!tie_swarm.run.join("results/1/4.json").exists());
    assert_judge_dir_empty(&tie_swarm);

    std::fs::remove_file(tie_swarm.package.join("arm-limit")).expect("clear arm-limit");
    std::fs::write(tie_swarm.package.join("open-g3"), "").expect("open g3");
    std::fs::write(tie_swarm.package.join("open-g4"), "").expect("open g4");
    std::fs::write(tie_swarm.package.join("open-recheck-3"), "").expect("open recheck 3");
    std::fs::write(tie_swarm.package.join("open-recheck-4"), "").expect("open recheck 4");

    let d1 = tie_swarm
        .command("drain")
        .args(["--max-submissions", "1"])
        .stdin(Stdio::null())
        .output()
        .expect("bounded drain 1");
    assert!(
        d1.status.success(),
        "{}",
        String::from_utf8_lossy(&d1.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&d1.stdout),
        "smenos: the run ended: drain_limit\n"
    );
    assert_eq!(tie_swarm.result("1", 2)["verdict"], "valid");
    assert!(!tie_swarm.run.join("results/1/3.json").exists());
    assert_judge_dir_empty(&tie_swarm);

    tie_swarm.continued("agents_ended");
    assert_eq!(tie_swarm.result("1", 3)["verdict"], "valid");
    assert_eq!(tie_swarm.result("1", 4)["verdict"], "valid");
    assert_judge_dir_empty(&tie_swarm);

    let sig_swarm = Swarm::new(&[r#"
echo 'g1' > answer; submit answer > /dev/null
await test -e "$PACKAGE/arm-started-g1"
echo 'g2' > answer; submit answer > /dev/null
await test -e "$PACKAGE/arm-started-g2"
echo 'g3' > answer; submit answer > /dev/null
idle"#])
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "sandbox": "none",
        "command": r#"set -f; set -- $(cat answer)
gate=$1
if [ -e "$PACKAGE/arm-limit" ]; then
  touch "$PACKAGE/arm-started-$gate"
  until [ -e "$PACKAGE/fire-limit" ]; do sleep 0.02; done
  echo "limit" >&2
  exit 3
fi
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":10,\"notes\":\"$gate\"}""#,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "recheck": {
            "command": tie_recheck,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(sig_swarm.package.join("arm-limit"), "").expect("arm limit");
    let sig_run = sig_swarm.spawn();
    wait_for("3 submissions queued before limit", || {
        sig_swarm.events_named("submission").len() == 3 && sig_swarm.run.join("judge/1").exists()
    });
    std::fs::write(sig_swarm.package.join("fire-limit"), "").expect("fire limit");
    let sig_run_out = finished(sig_run);
    assert!(sig_run_out.status.success());
    assert_eq!(sig_swarm.end()["reason"], "judge_usage_limit");
    std::fs::remove_file(sig_swarm.package.join("arm-limit")).expect("clear arm-limit");
    std::fs::remove_file(sig_swarm.package.join("fire-limit")).expect("clear fire-limit");

    let mut drain_sig = sig_swarm
        .command("drain")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn drain for sigterm");
    wait_for("drain started g1 and g2", || {
        sig_swarm.package.join("started-g1").exists()
            && sig_swarm.package.join("started-g2").exists()
    });
    std::fs::write(sig_swarm.package.join("open-g2"), "").expect("open g2");
    wait_for("g2 in ready and g3 started", || {
        !sig_swarm.run.join("judge/2/work").exists()
            && sig_swarm.package.join("started-g3").exists()
    });
    std::fs::write(sig_swarm.package.join("open-g1"), "").expect("open g1");
    wait_for("g2 entered recheck while g3 in command", || {
        sig_swarm.package.join("recheck-started-2").exists()
    });
    signal(&drain_sig, "TERM");
    let _ = exited(&mut drain_sig);
    std::fs::write(sig_swarm.package.join("open-recheck-2"), "").expect("open recheck 2");
    std::fs::write(sig_swarm.package.join("open-g3"), "").expect("open g3");
    std::fs::write(sig_swarm.package.join("open-recheck-3"), "").expect("open recheck 3");
    wait_for(
        "interrupted drain settled in-flight recheck and judging",
        || sig_swarm.events_named("end").len() == 2,
    );
    assert_eq!(sig_swarm.last_end()["reason"], "interrupted");
    assert_eq!(sig_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(sig_swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(sig_swarm.result("1", 3)["verdict"], "valid");
    assert_judge_dir_empty(&sig_swarm);
}
