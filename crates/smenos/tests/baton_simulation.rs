mod baton_sim_support;

use baton_sim_support::{
    FRONTIER_JUDGE, Harness, MEASURE_JUDGE, SplitMix64, must, must_some,
    mutant_nadir_infinity_3d_evict, mutant_offline_thin_2d, mutant_valid_only_record, read_json,
    read_string, sim_covers_within_eps, sim_strictly_dominates, write_bytes,
    write_snapshot_and_query_standing,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::process::Stdio;

#[test]
fn three_metric_crowding_preserves_balanced_center_over_nadir_outlier() {
    let body = r#"
submit_json() {
    printf '%s\n' "$1" > answer
    n=$(submit answer)
    await_judged "$n"
}
submit_json '{"valid":true,"metrics":{"m1":100.0,"m2":50.0,"m3":50.0},"notes":"e1"}'
submit_json '{"valid":true,"metrics":{"m1":50.0,"m2":100.0,"m3":50.0},"notes":"e2"}'
submit_json '{"valid":true,"metrics":{"m1":60.0,"m2":60.0,"m3":100.0},"notes":"e3"}'
submit_json '{"valid":true,"metrics":{"m1":0.0,"m2":99.0,"m3":51.0},"notes":"nadir_m1"}'
submit_json '{"valid":true,"metrics":{"m1":75.0,"m2":75.0,"m3":75.0},"notes":"balanced"}'
exit 1
"#;
    let judge = json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "pareto-frontier",
            "metrics": { "m1": "higher", "m2": "higher", "m3": "higher" },
            "max_entries": 4
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864
    });
    let harness = Harness::new(&[body], judge);
    harness.run_to_end("run");

    let frontier = read_json(&harness.run.join("frontier/frontier.json"));
    let ids: Vec<u64> = must_some(frontier.as_array(), "frontier.json array")
        .iter()
        .map(|entry| must_some(entry["id"].as_u64(), "frontier entry id"))
        .collect();
    assert_eq!(
        ids,
        vec![1, 2, 3, 5],
        "expected balanced #5 kept over nadir #4: {frontier}"
    );
    assert!(harness.run.join("frontier/5/answer").is_file());
    assert!(!harness.run.join("frontier/4").exists());

    let uncapped_agent1 = r#"
if [ ! -e "$SMENOS_RUN/results/1/5.json" ]; then
    submit_json() {
        printf '%s\n' "$1" > answer
        n=$(submit answer)
        await_judged "$n"
    }
    submit_json '{"valid":true,"metrics":{"m1":100.0,"m2":50.0,"m3":50.0},"notes":"e1"}'
    submit_json '{"valid":true,"metrics":{"m1":50.0,"m2":100.0,"m3":50.0},"notes":"e2"}'
    submit_json '{"valid":true,"metrics":{"m1":60.0,"m2":60.0,"m3":100.0},"notes":"e3"}'
    submit_json '{"valid":true,"metrics":{"m1":0.0,"m2":99.0,"m3":51.0},"notes":"nadir_m1"}'
    submit_json '{"valid":true,"metrics":{"m1":75.0,"m2":75.0,"m3":75.0},"notes":"balanced"}'
fi
exit 1
"#;
    let uncapped_judge = json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "pareto-frontier",
            "metrics": { "m1": "higher", "m2": "higher", "m3": "higher" }
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864
    });
    let mut uncapped = Harness::new(
        &[uncapped_agent1, "exit 1", "exit 1", "exit 1"],
        uncapped_judge,
    );
    uncapped.config["agents"] = json!(4);
    uncapped.config["relay"] = json!({ "leg_budget_dollars": 5.0 });
    uncapped.run_to_end("run");
    let replace_out = must(
        uncapped
            .cmd("replace")
            .arg(&uncapped.run)
            .arg("3")
            .stdin(Stdio::null())
            .output(),
        "smenos replace 3",
    );
    assert!(
        replace_out.status.success(),
        "replace failed: {}",
        String::from_utf8_lossy(&replace_out.stderr)
    );
    uncapped.run_to_end("continue");
    let task_md = read_string(&uncapped.run.join("agents/3/task.md"));
    assert!(
        task_md.contains("seeded with the files of frontier entry 5"),
        "expected rank index 3 in frontier_by_crowding to be balanced entry 5, got:\n{task_md}"
    );
}

#[test]
fn withdrawal_under_min_delta_and_epsilon_never_regresses_active_baton() {
    let record_body = r#"
submit_json() {
    printf '%s\n' "$1" > answer
    n=$(submit answer)
    await_judged "$n"
}
submit_json '{"valid":true,"measure":10.0,"notes":"r1"}'
submit_json '{"valid":true,"measure":10.8,"notes":"r2_within_delta"}'
submit_json '{"valid":true,"measure":11.5,"notes":"r3_new_record"}'
submit_json '{"valid":true,"measure":5.0,"withdraws":[1],"notes":"r4_withdraws_r1"}'
exit 1
"#;
    let record_judge = json!({
        "sandbox": "none",
        "command": MEASURE_JUDGE,
        "objective": {
            "kind": "single-direction",
            "direction": "higher",
            "min_delta": 1.0
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864
    });
    let rec_harness = Harness::new(&[record_body], record_judge);
    rec_harness.run_to_end("run");

    let record_meta = read_json(&rec_harness.run.join("record/record.json"));
    assert_eq!(
        record_meta,
        json!({ "id": 3, "measure": 11.5 }),
        "record regressed after withdrawing displaced #1: {record_meta}"
    );
    let rec_results = rec_harness.results_json();
    let standing_ids: Vec<u64> = rec_results
        .iter()
        .filter(|entry| entry["standing"] == "record")
        .map(|entry| must_some(entry["id"].as_u64(), "id"))
        .collect();
    assert_eq!(standing_ids, vec![3]);

    let fallback_body = r#"
submit_json() {
    printf '%s\n' "$1" > answer
    n=$(submit answer)
    await_judged "$n"
}
submit_json '{"valid":true,"measure":10.0,"notes":"r1"}'
submit_json '{"valid":true,"measure":10.2,"notes":"r2"}'
submit_json '{"valid":true,"measure":10.9,"notes":"r3_best_remaining"}'
submit_json '{"valid":true,"measure":5.0,"withdraws":[1],"notes":"r4_withdraws_holder"}'
exit 1
"#;
    let fallback_judge = json!({
        "sandbox": "none",
        "command": MEASURE_JUDGE,
        "objective": {
            "kind": "single-direction",
            "direction": "higher",
            "min_delta": 1.0
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864
    });
    let fb_harness = Harness::new(&[fallback_body], fallback_judge);
    fb_harness.run_to_end("run");
    let fb_meta = read_json(&fb_harness.run.join("record/record.json"));
    assert_eq!(
        fb_meta,
        json!({ "id": 3, "measure": 10.9 }),
        "fallback after withdrawing sole holder #1 should pick best remaining #3 (10.9), not #2 (10.2): {fb_meta}"
    );

    let frontier_body = r#"
submit_json() {
    printf '%s\n' "$1" > answer
    n=$(submit answer)
    await_judged "$n"
}
submit_json '{"valid":true,"metrics":{"m":10.0},"notes":"f1"}'
submit_json '{"valid":true,"metrics":{"m":10.8},"notes":"f2_covered"}'
submit_json '{"valid":true,"metrics":{"m":11.5},"notes":"f3_new_frontier"}'
submit_json '{"valid":true,"metrics":{"m":5.0},"withdraws":[1],"notes":"f4_withdraws_f1"}'
exit 1
"#;
    let frontier_judge = json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "pareto-frontier",
            "metrics": { "m": "higher" },
            "epsilon": { "m": 1.0 }
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864
    });
    let fr_harness = Harness::new(&[frontier_body], frontier_judge);
    fr_harness.run_to_end("run");
    let fr_meta = read_json(&fr_harness.run.join("frontier/frontier.json"));
    assert_eq!(
        fr_meta,
        json!([{ "id": 3, "metrics": { "m": 11.5 } }]),
        "frontier regressed to dominated #2 after withdrawing #1: {fr_meta}"
    );
}

#[test]
fn online_thin_crowding_prevents_evicted_ghost_from_epsilon_blocking_later_improvement() {
    let body = r#"
submit_json() {
    printf '%s\n' "$1" > answer
    n=$(submit answer)
    await_judged "$n"
}
submit_json '{"valid":true,"metrics":{"a":100.0,"b":0.0},"notes":"p1"}'
submit_json '{"valid":true,"metrics":{"a":0.0,"b":100.0},"notes":"p2"}'
submit_json '{"valid":true,"metrics":{"a":99.8,"b":50.0},"notes":"p3_thinned_immediately"}'
submit_json '{"valid":true,"metrics":{"a":100.5,"b":50.5},"notes":"p4_dominates_p1"}'
exit 1
"#;
    let judge = json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "pareto-frontier",
            "metrics": { "a": "higher", "b": "higher" },
            "epsilon": { "a": 1.0, "b": 1.0 },
            "max_entries": 2
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864
    });
    let harness = Harness::new(&[body], judge);
    harness.run_to_end("run");
    let frontier = read_json(&harness.run.join("frontier/frontier.json"));
    assert_eq!(
        frontier,
        json!([
            { "id": 2, "metrics": { "a": 0.0, "b": 100.0 } },
            { "id": 4, "metrics": { "a": 100.5, "b": 50.5 } }
        ]),
        "thinned-out ghost #3 blocked #4 from replacing dominated #1: {frontier}"
    );
}

#[test]
fn capped_frontier_multi_eviction_refills_and_blocks_strictly_dominated_points() {
    let body = r#"
submit_json() {
    printf '%s\n' "$1" > answer
    n=$(submit answer)
    await_judged "$n"
}
submit_json '{"valid":true,"metrics":{"a":10.0,"b":0.0},"notes":"p1"}'
submit_json '{"valid":true,"metrics":{"a":0.0,"b":10.0},"notes":"p2"}'
submit_json '{"valid":true,"metrics":{"a":5.0,"b":5.0},"notes":"p3"}'
submit_json '{"valid":true,"metrics":{"a":4.0,"b":5.5},"notes":"p4_thinned"}'
submit_json '{"valid":true,"metrics":{"a":11.0,"b":5.2},"notes":"p5_evicts_p1_and_p3"}'
submit_json '{"valid":true,"metrics":{"a":3.0,"b":5.4},"notes":"p6_dominated_by_p4"}'
exit 1
"#;
    let judge = json!({
        "sandbox": "none",
        "command": FRONTIER_JUDGE,
        "objective": {
            "kind": "pareto-frontier",
            "metrics": { "a": "higher", "b": "higher" },
            "max_entries": 3
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864
    });
    let harness = Harness::new(&[body], judge);
    harness.run_to_end("run");
    let frontier = read_json(&harness.run.join("frontier/frontier.json"));
    assert_eq!(
        frontier,
        json!([
            { "id": 2, "metrics": { "a": 0.0, "b": 10.0 } },
            { "id": 4, "metrics": { "a": 4.0, "b": 5.5 } },
            { "id": 5, "metrics": { "a": 11.0, "b": 5.2 } }
        ]),
        "expected #4 refilled and dominated #6 rejected, got: {frontier}"
    );
}

#[test]
fn negative_zero_ieee_ulp_delta_and_results_read_hardening() {
    let body = r#"
submit_json() {
    printf '%s\n' "$1" > answer
    n=$(submit answer)
    await_judged "$n"
}
submit_json '{"valid":true,"measure":-0.0,"notes":"neg_zero"}'
submit_json '{"valid":true,"measure":9007199254740994.0,"notes":"ulp_base"}'
submit_json '{"valid":true,"measure":9007199254740996.0,"notes":"ulp_plus_two"}'
exit 1
"#;
    let judge = json!({
        "sandbox": "none",
        "command": MEASURE_JUDGE,
        "objective": {
            "kind": "single-direction",
            "direction": "higher",
            "min_delta": 1.0
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864
    });
    let harness = Harness::new(&[body], judge);
    harness.run_to_end("run");

    let r1_raw = read_string(&harness.run.join("results/1/1.json"));
    assert!(
        !r1_raw.contains("-0.0") && !r1_raw.contains(":-0"),
        "expected -0.0 canonicalized to 0.0 in result json: {r1_raw}"
    );

    let record_meta = read_json(&harness.run.join("record/record.json"));
    assert_eq!(
        record_meta,
        json!({ "id": 3, "measure": 9007199254740996.0 }),
        "ULP rounding in held + min_delta falsely rejected +2.0 improvement over min_delta 1.0: {record_meta}"
    );

    write_bytes(&harness.run.join("results/stray-note.txt"), b"ignore me\n");
    let status = harness.status_json();
    assert_eq!(status["submissions"]["total"], 3);

    must(
        std::fs::remove_dir_all(harness.run.join("results/1/1")),
        "remove submission 1 files dir",
    );
    let id1_out = must(
        harness
            .cmd("results")
            .arg(&harness.run)
            .args(["--id", "1", "--json"])
            .stdin(Stdio::null())
            .output(),
        "results --id 1 --json",
    );
    assert!(id1_out.status.success());
    let id1_json: Value = must(serde_json::from_slice(&id1_out.stdout), "parse id1");
    assert_eq!(id1_json["files"], json!(["answer"]));

    let dup_dir = harness.run.join("results/2");
    must(std::fs::create_dir_all(&dup_dir), "mkdir results/2");
    let mut dup_val = read_json(&harness.run.join("results/1/1.json"));
    dup_val["agent"] = json!(2);
    write_bytes(&dup_dir.join("1.json"), dup_val.to_string().as_bytes());
    let dup_out = must(
        harness
            .cmd("results")
            .arg(&harness.run)
            .arg("--json")
            .stdin(Stdio::null())
            .output(),
        "results with duplicate id",
    );
    assert!(
        !dup_out.status.success(),
        "expected duplicate result number across author dirs to be rejected"
    );
    let dup_err = String::from_utf8_lossy(&dup_out.stderr);
    assert!(
        dup_err.contains("duplicate") && dup_err.contains('1'),
        "expected clear duplicate error, got: {dup_err}"
    );
}

#[test]
fn bounded_judge_stdout_streams_64_mib_rejects_over_1_mib_line_and_parses_16_kib_preflight_notes() {
    let stream_judge = json!({
        "sandbox": "none",
        "command": "python3 -c 'import sys; chunk = \"x\" * 65535 + \"\\n\"; [sys.stdout.write(chunk) for _ in range(1024)]; sys.stdout.write(\"{\\\"valid\\\":true,\\\"metrics\\\":{\\\"a\\\":-0.0,\\\"b\\\":42.5},\\\"notes\\\":\\\"streamed\\\"}\\n\")'",
        "objective": {
            "kind": "pareto-frontier",
            "metrics": { "a": "higher", "b": "higher" }
        },
        "time_limit_seconds": 30,
        "memory_bytes": 134217728
    });
    let harness = Harness::new(&[], stream_judge);
    let sub_dir = harness.root.join("sub");
    write_bytes(&sub_dir.join("answer"), b"ok\n");

    let stream_out = must(
        harness
            .cmd("test-judge")
            .arg(&harness.package)
            .arg(&sub_dir)
            .arg("--json")
            .stdin(Stdio::null())
            .output(),
        "test-judge 64 MiB stdout",
    );
    assert!(
        stream_out.status.success(),
        "64 MiB test-judge failed: {}",
        String::from_utf8_lossy(&stream_out.stderr)
    );
    let stream_raw = must(String::from_utf8(stream_out.stdout), "utf8 stream_out");
    assert!(
        !stream_raw.contains("-0.0") && !stream_raw.contains(":-0"),
        "expected -0.0 canonicalized in test-judge output: {stream_raw}"
    );
    let stream_json: Value = must(serde_json::from_str(&stream_raw), "parse stream_json");
    assert_eq!(stream_json["valid"], true);
    assert_eq!(stream_json["metrics"]["a"], 0.0);
    assert_eq!(stream_json["metrics"]["b"], 42.5);

    let over_1mib_judge = json!({
        "sandbox": "none",
        "command": "python3 -c 'import sys, json; sys.stdout.write(json.dumps({\"valid\": True, \"measure\": 1.0, \"notes\": \"n\" * 1050000}) + \"\\n\")'",
        "objective": {
            "kind": "single-direction",
            "direction": "higher"
        },
        "time_limit_seconds": 30,
        "memory_bytes": 134217728
    });
    write_bytes(
        &harness.package.join("judge.json"),
        over_1mib_judge.to_string().as_bytes(),
    );
    let over_out = must(
        harness
            .cmd("test-judge")
            .arg(&harness.package)
            .arg(&sub_dir)
            .arg("--json")
            .stdin(Stdio::null())
            .output(),
        "test-judge >1 MiB line",
    );
    assert!(
        !over_out.status.success(),
        "expected >1 MiB last line to fail"
    );
    let over_json: Value = must(serde_json::from_slice(&over_out.stdout), "parse over_json");
    assert_eq!(over_json["valid"], false);
    assert_eq!(over_json["failure_reason"], "judge_error");
    let over_notes = must_some(over_json["notes"].as_str(), "over_json notes");
    assert!(
        over_notes.len() < 4096,
        "expected bounded notes on >1 MiB rejection, got {} bytes",
        over_notes.len()
    );

    let malformed_big_judge = json!({
        "sandbox": "none",
        "command": "python3 -c 'import sys; sys.stdout.write(\"NOT_JSON_\" + \"z\" * 60000 + \"\\n\")'",
        "objective": {
            "kind": "single-direction",
            "direction": "higher"
        },
        "time_limit_seconds": 30,
        "memory_bytes": 134217728
    });
    write_bytes(
        &harness.package.join("judge.json"),
        malformed_big_judge.to_string().as_bytes(),
    );
    let mal_out = must(
        harness
            .cmd("test-judge")
            .arg(&harness.package)
            .arg(&sub_dir)
            .arg("--json")
            .stdin(Stdio::null())
            .output(),
        "test-judge 60 KiB malformed line",
    );
    assert!(!mal_out.status.success());
    let mal_json: Value = must(serde_json::from_slice(&mal_out.stdout), "parse mal_json");
    assert_eq!(mal_json["failure_reason"], "judge_error");
    let mal_notes = must_some(mal_json["notes"].as_str(), "mal_notes");
    assert!(
        mal_notes.chars().count() <= 1300,
        "expected diagnostic echo preview truncated near 1024 chars, got {} chars",
        mal_notes.chars().count()
    );

    let preflight_16k_judge = json!({
        "sandbox": "none",
        "preflight": {
            "command": "python3 -c 'import sys, json; sys.stdout.write(\"prelude\\n\" + json.dumps({\"notes\": \"PF_START_\" + \"p\" * 16000 + \"_PF_END\"}) + \"\\n\"); sys.exit(1)'",
            "time_limit_seconds": 20,
            "memory_bytes": 134217728
        },
        "command": "echo '{\"valid\":true,\"measure\":1.0}'",
        "objective": {
            "kind": "single-direction",
            "direction": "higher"
        },
        "time_limit_seconds": 30,
        "memory_bytes": 134217728
    });
    write_bytes(
        &harness.package.join("judge.json"),
        preflight_16k_judge.to_string().as_bytes(),
    );
    let pf_out = must(
        harness
            .cmd("test-judge")
            .arg(&harness.package)
            .arg(&sub_dir)
            .arg("--json")
            .stdin(Stdio::null())
            .output(),
        "test-judge 16 KiB preflight JSON notes",
    );
    assert!(!pf_out.status.success());
    let pf_json: Value = must(serde_json::from_slice(&pf_out.stdout), "parse pf_json");
    assert_eq!(pf_json["preflight"], "failed");
    assert_eq!(pf_json["failure_reason"], "preflight");
    let pf_notes = must_some(pf_json["notes"].as_str(), "pf_notes");
    assert!(
        pf_notes.starts_with("PF_START_")
            && pf_notes.ends_with("_PF_END")
            && pf_notes.len() > 16000,
        "expected full 16 KiB preflight JSON notes extracted cleanly, got len={}: {}",
        pf_notes.len(),
        &pf_notes[..pf_notes.len().min(120)]
    );
}

#[test]
fn multi_seed_randomized_baton_simulator_verifies_isomorphism_and_pareto_invariants() {
    let mut harness = Harness::new(
        &[],
        json!({
            "sandbox": "none",
            "command": FRONTIER_JUDGE,
            "objective": { "kind": "catalog" },
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        }),
    );
    harness.config["agents"] = json!(3);
    write_bytes(
        &harness.run.join("config.json"),
        harness.config.to_string().as_bytes(),
    );

    for seed in 1_u64..=16 {
        let mut rng = SplitMix64::new(seed.wrapping_mul(0xA5A5_5A5A_F0F0_0F0F));
        let is_higher = (seed % 2) == 1;
        let dir_str = if is_higher { "higher" } else { "lower" };
        let delta = ((rng.range_usize(5) + 2) as f64) * 2.0;
        let total = 18 + rng.range_usize(10);

        let mut scores: Vec<f64> = Vec::with_capacity(total);
        let mut withdrawn_by: Vec<Option<u64>> = vec![None; total];
        let mut alive_indices: Vec<usize> = Vec::new();

        for idx in 0..total {
            let id = (idx + 1) as u64;
            let raw = if idx.is_multiple_of(7) {
                -0.0
            } else {
                (rng.next_f64_unit() * 20.0) - 5.0
            };
            scores.push(raw);
            if !alive_indices.is_empty() && rng.range_usize(3) == 0 {
                let pick = rng.range_usize(alive_indices.len());
                let victim = alive_indices.swap_remove(pick);
                withdrawn_by[victim] = Some(id);
            }
            alive_indices.push(idx);
        }

        let mut single_entries = Vec::with_capacity(total);
        let mut pareto_1d_entries = Vec::with_capacity(total);
        for idx in 0..total {
            let id = (idx + 1) as u64;
            let agent = ((idx % 3) + 1) as u32;
            let s = scores[idx];
            let single_val = match withdrawn_by[idx] {
                None => json!({
                    "number": id,
                    "agent": agent,
                    "leg": 1,
                    "leg_number": id,
                    "at": 1000 + id,
                    "files": ["answer"],
                    "verdict": "valid",
                    "measure": s,
                    "notes": "ok"
                }),
                Some(by) => json!({
                    "number": id,
                    "agent": agent,
                    "leg": 1,
                    "leg_number": id,
                    "at": 1000 + id,
                    "files": ["answer"],
                    "verdict": "withdrawn",
                    "measure": s,
                    "withdrawn_by": by,
                    "notes": "ok"
                }),
            };
            let pareto_val = match withdrawn_by[idx] {
                None => json!({
                    "number": id,
                    "agent": agent,
                    "leg": 1,
                    "leg_number": id,
                    "at": 1000 + id,
                    "files": ["answer"],
                    "verdict": "valid",
                    "metrics": { "m": s },
                    "notes": "ok"
                }),
                Some(by) => json!({
                    "number": id,
                    "agent": agent,
                    "leg": 1,
                    "leg_number": id,
                    "at": 1000 + id,
                    "files": ["answer"],
                    "verdict": "withdrawn",
                    "metrics": { "m": s },
                    "withdrawn_by": by,
                    "notes": "ok"
                }),
            };
            single_entries.push((id, agent, single_val));
            pareto_1d_entries.push((id, agent, pareto_val));
        }

        let single_standing = write_snapshot_and_query_standing(
            &harness,
            json!({
                "kind": "single-direction",
                "direction": dir_str,
                "min_delta": delta
            }),
            &single_entries,
        );
        let pareto_1d_standing = write_snapshot_and_query_standing(
            &harness,
            json!({
                "kind": "pareto-frontier",
                "metrics": { "m": dir_str },
                "epsilon": { "m": delta }
            }),
            &pareto_1d_entries,
        );
        assert_eq!(
            single_standing, pareto_1d_standing,
            "seed {seed}: 1D pareto-frontier and single-direction diverged"
        );
        if let Some(&winner_id) = single_standing.iter().next() {
            let winner_score = scores[(winner_id - 1) as usize];
            for idx in 0..total {
                if withdrawn_by[idx].is_none() {
                    let s = scores[idx];
                    let beats = if is_higher {
                        s > winner_score && (s - winner_score) > delta
                    } else {
                        s < winner_score && (winner_score - s) > delta
                    };
                    assert!(
                        !beats,
                        "seed {seed}: valid entry {} (score {s}) beats active record {winner_id} (score {winner_score}) beyond min_delta {delta}",
                        idx + 1
                    );
                }
            }
        }

        for withdraw_step in 1..total {
            let step_id = (withdraw_step + 1) as u64;
            let victims: Vec<u64> = (0..withdraw_step)
                .filter(|&v| withdrawn_by[v] == Some(step_id))
                .map(|v| (v + 1) as u64)
                .collect();
            if victims.is_empty() {
                continue;
            }
            let mut prefix_entries = Vec::with_capacity(withdraw_step);
            for idx in 0..withdraw_step {
                let id = (idx + 1) as u64;
                let agent = ((idx % 3) + 1) as u32;
                let s = scores[idx];
                let val = match withdrawn_by[idx].filter(|&by| by < step_id) {
                    None => json!({
                        "number": id,
                        "agent": agent,
                        "leg": 1,
                        "leg_number": id,
                        "at": 1000 + id,
                        "files": ["answer"],
                        "verdict": "valid",
                        "measure": s,
                        "notes": "ok"
                    }),
                    Some(by) => json!({
                        "number": id,
                        "agent": agent,
                        "leg": 1,
                        "leg_number": id,
                        "at": 1000 + id,
                        "files": ["answer"],
                        "verdict": "withdrawn",
                        "measure": s,
                        "withdrawn_by": by,
                        "notes": "ok"
                    }),
                };
                prefix_entries.push((id, agent, val));
            }
            let before_standing = write_snapshot_and_query_standing(
                &harness,
                json!({
                    "kind": "single-direction",
                    "direction": dir_str,
                    "min_delta": delta
                }),
                &prefix_entries,
            );
            if let Some(&incumbent_before) = before_standing.iter().next()
                && !victims.contains(&incumbent_before)
            {
                let mut post_entries = Vec::with_capacity(withdraw_step + 1);
                for idx in 0..=withdraw_step {
                    let id = (idx + 1) as u64;
                    let agent = ((idx % 3) + 1) as u32;
                    let s = scores[idx];
                    let val = match withdrawn_by[idx].filter(|&by| by <= step_id) {
                        None => json!({
                            "number": id,
                            "agent": agent,
                            "leg": 1,
                            "leg_number": id,
                            "at": 1000 + id,
                            "files": ["answer"],
                            "verdict": "valid",
                            "measure": s,
                            "notes": "ok"
                        }),
                        Some(by) => json!({
                            "number": id,
                            "agent": agent,
                            "leg": 1,
                            "leg_number": id,
                            "at": 1000 + id,
                            "files": ["answer"],
                            "verdict": "withdrawn",
                            "measure": s,
                            "withdrawn_by": by,
                            "notes": "ok"
                        }),
                    };
                    post_entries.push((id, agent, val));
                }
                let after_standing = write_snapshot_and_query_standing(
                    &harness,
                    json!({
                        "kind": "single-direction",
                        "direction": dir_str,
                        "min_delta": delta
                    }),
                    &post_entries,
                );
                let after_id = must_some(after_standing.iter().next().copied(), "after_id");
                assert!(
                    after_id == incumbent_before || after_id == step_id,
                    "seed {seed} step {step_id}: withdrawing non-incumbent {victims:?} regressed incumbent {incumbent_before} to {after_id}"
                );
            }
        }
    }

    for seed in 1_u64..=16 {
        let mut rng = SplitMix64::new(seed.wrapping_mul(0x1234_5678_9ABC_DEF1));
        let dims = 2 + (seed as usize % 3);
        let higher: Vec<bool> = (0..dims)
            .map(|d| (seed as usize + d).is_multiple_of(2))
            .collect();
        let eps: Vec<f64> = if seed.is_multiple_of(2) {
            vec![0.0; dims]
        } else {
            (0..dims)
                .map(|_| (rng.range_usize(3) as f64) * 0.5)
                .collect()
        };
        let all_zero_eps = eps.iter().all(|&e| e == 0.0);
        let mut metrics_spec = BTreeMap::new();
        let mut eps_spec = BTreeMap::new();
        for d in 0..dims {
            let key = format!("m{}", d + 1);
            metrics_spec.insert(key.clone(), if higher[d] { "higher" } else { "lower" });
            eps_spec.insert(key, eps[d]);
        }

        let total = 20 + rng.range_usize(8);
        let mut points: Vec<Vec<f64>> = Vec::with_capacity(total);
        let mut withdrawn_by: Vec<Option<u64>> = vec![None; total];
        let mut alive_indices: Vec<usize> = Vec::new();
        for idx in 0..total {
            let id = (idx + 1) as u64;
            let pt: Vec<f64> = (0..dims)
                .map(|_| (rng.next_f64_unit() * 30.0) - 10.0)
                .collect();
            points.push(pt);
            if !alive_indices.is_empty() && rng.range_usize(3) == 0 {
                let pick = rng.range_usize(alive_indices.len());
                let victim = alive_indices.swap_remove(pick);
                withdrawn_by[victim] = Some(id);
            }
            alive_indices.push(idx);
        }

        let mut entries = Vec::with_capacity(total);
        for idx in 0..total {
            let id = (idx + 1) as u64;
            let agent = ((idx % 3) + 1) as u32;
            let mut m_obj = serde_json::Map::new();
            for (d, &coord) in points[idx].iter().enumerate() {
                m_obj.insert(format!("m{}", d + 1), json!(coord));
            }
            let val = match withdrawn_by[idx] {
                None => json!({
                    "number": id,
                    "agent": agent,
                    "leg": 1,
                    "leg_number": id,
                    "at": 1000 + id,
                    "files": ["answer"],
                    "verdict": "valid",
                    "metrics": Value::Object(m_obj),
                    "notes": "ok"
                }),
                Some(by) => json!({
                    "number": id,
                    "agent": agent,
                    "leg": 1,
                    "leg_number": id,
                    "at": 1000 + id,
                    "files": ["answer"],
                    "verdict": "withdrawn",
                    "metrics": Value::Object(m_obj),
                    "withdrawn_by": by,
                    "notes": "ok"
                }),
            };
            entries.push((id, agent, val));
        }

        let uncapped_standing = write_snapshot_and_query_standing(
            &harness,
            json!({
                "kind": "pareto-frontier",
                "metrics": metrics_spec,
                "epsilon": eps_spec
            }),
            &entries,
        );
        let active_vec: Vec<usize> = uncapped_standing
            .iter()
            .map(|&id| (id - 1) as usize)
            .collect();
        for &i in &active_vec {
            assert!(
                withdrawn_by[i].is_none(),
                "seed {seed}: withdrawn entry in frontier"
            );
            for &j in &active_vec {
                if i != j {
                    assert!(
                        !sim_strictly_dominates(&points[i], &points[j], &higher),
                        "seed {seed}: active frontier entry {} dominates {}",
                        i + 1,
                        j + 1
                    );
                }
            }
        }
        for idx in 0..total {
            if withdrawn_by[idx].is_none() {
                let covered = active_vec
                    .iter()
                    .any(|&f| sim_covers_within_eps(&points[f], &points[idx], &higher, &eps));
                assert!(
                    covered,
                    "seed {seed}: valid point {} not epsilon-covered by active frontier",
                    idx + 1
                );
            }
        }

        let cap = dims + 1;
        let capped_standing = write_snapshot_and_query_standing(
            &harness,
            json!({
                "kind": "pareto-frontier",
                "metrics": metrics_spec,
                "epsilon": eps_spec,
                "max_entries": cap
            }),
            &entries,
        );
        assert!(
            capped_standing.len() <= cap,
            "seed {seed}: capped frontier len {} > cap {cap}",
            capped_standing.len()
        );
        let capped_vec: Vec<usize> = capped_standing
            .iter()
            .map(|&id| (id - 1) as usize)
            .collect();
        for &i in &capped_vec {
            for &j in &capped_vec {
                if i != j {
                    assert!(
                        !sim_strictly_dominates(&points[i], &points[j], &higher),
                        "seed {seed}: capped frontier entry {} dominates {}",
                        i + 1,
                        j + 1
                    );
                }
            }
            for (v_idx, v_pt) in points.iter().enumerate() {
                if withdrawn_by[v_idx].is_none() && v_idx != i && (all_zero_eps || v_idx < i) {
                    assert!(
                        !sim_strictly_dominates(v_pt, &points[i], &higher),
                        "seed {seed}: alive valid result {} strictly dominates capped frontier entry {}",
                        v_idx + 1,
                        i + 1
                    );
                }
            }
        }
    }
}

#[test]
fn planted_mutations_are_detected_by_simulator_oracle() {
    let harness = Harness::new(
        &[],
        json!({
            "sandbox": "none",
            "command": FRONTIER_JUDGE,
            "objective": { "kind": "catalog" },
            "time_limit_seconds": 30,
            "memory_bytes": 67108864
        }),
    );

    let seq = [
        (1_u64, 10.0_f64, Some(4_u64)),
        (2, 10.8, None),
        (3, 11.5, None),
        (4, 5.0, None),
    ];
    let mutant_rec = mutant_valid_only_record(&seq, 1.0);
    let snap_entries: Vec<(u64, u32, Value)> = seq
        .iter()
        .map(|&(id, m, w)| {
            let val = match w {
                None => json!({
                    "number": id, "agent": 1, "leg": 1, "leg_number": id,
                    "at": 1000 + id, "files": ["answer"], "verdict": "valid",
                    "measure": m, "notes": "ok"
                }),
                Some(by) => json!({
                    "number": id, "agent": 1, "leg": 1, "leg_number": id,
                    "at": 1000 + id, "files": ["answer"], "verdict": "withdrawn",
                    "measure": m, "withdrawn_by": by, "notes": "ok"
                }),
            };
            (id, 1, val)
        })
        .collect();
    let live_rec = write_snapshot_and_query_standing(
        &harness,
        json!({ "kind": "single-direction", "direction": "higher", "min_delta": 1.0 }),
        &snap_entries,
    );
    assert_eq!(mutant_rec, Some(2));
    assert_eq!(live_rec, HashSet::from([3]));
    assert_ne!(live_rec, mutant_rec.into_iter().collect::<HashSet<_>>());

    let ulp_seq = [
        (1_u64, 9_007_199_254_740_994.0_f64, None),
        (2, 9_007_199_254_740_996.0, None),
    ];
    let mutant_ulp = mutant_valid_only_record(&ulp_seq, 1.0);
    let ulp_entries: Vec<(u64, u32, Value)> = ulp_seq
        .iter()
        .map(|&(id, m, _)| {
            (
                id,
                1,
                json!({
                    "number": id, "agent": 1, "leg": 1, "leg_number": id,
                    "at": 1000 + id, "files": ["answer"], "verdict": "valid",
                    "measure": m, "notes": "ok"
                }),
            )
        })
        .collect();
    let live_ulp = write_snapshot_and_query_standing(
        &harness,
        json!({ "kind": "single-direction", "direction": "higher", "min_delta": 1.0 }),
        &ulp_entries,
    );
    assert_eq!(mutant_ulp, Some(1));
    assert_eq!(live_ulp, HashSet::from([2]));

    let pts_3d = [
        (1_u64, [100.0, 50.0, 50.0]),
        (2, [50.0, 100.0, 50.0]),
        (3, [60.0, 60.0, 100.0]),
        (4, [0.0, 99.0, 51.0]),
        (5, [75.0, 75.0, 75.0]),
    ];
    let mutant_3d = mutant_nadir_infinity_3d_evict(&pts_3d);
    let entries_3d: Vec<(u64, u32, Value)> = pts_3d
        .iter()
        .map(|&(id, p)| {
            (
                id,
                1,
                json!({
                    "number": id, "agent": 1, "leg": 1, "leg_number": id,
                    "at": 1000 + id, "files": ["answer"], "verdict": "valid",
                    "metrics": { "m1": p[0], "m2": p[1], "m3": p[2] }, "notes": "ok"
                }),
            )
        })
        .collect();
    let live_3d = write_snapshot_and_query_standing(
        &harness,
        json!({
            "kind": "pareto-frontier",
            "metrics": { "m1": "higher", "m2": "higher", "m3": "higher" },
            "max_entries": 4
        }),
        &entries_3d,
    );
    assert_eq!(mutant_3d, vec![1, 2, 3, 4]);
    assert_eq!(live_3d, HashSet::from([1, 2, 3, 5]));

    let pts_2d = [
        (1_u64, [100.0, 0.0]),
        (2, [0.0, 100.0]),
        (3, [99.8, 50.0]),
        (4, [100.5, 50.5]),
    ];
    let mutant_2d = mutant_offline_thin_2d(&pts_2d, 1.0, 2);
    let entries_2d: Vec<(u64, u32, Value)> = pts_2d
        .iter()
        .map(|&(id, p)| {
            (
                id,
                1,
                json!({
                    "number": id, "agent": 1, "leg": 1, "leg_number": id,
                    "at": 1000 + id, "files": ["answer"], "verdict": "valid",
                    "metrics": { "a": p[0], "b": p[1] }, "notes": "ok"
                }),
            )
        })
        .collect();
    let live_2d = write_snapshot_and_query_standing(
        &harness,
        json!({
            "kind": "pareto-frontier",
            "metrics": { "a": "higher", "b": "higher" },
            "epsilon": { "a": 1.0, "b": 1.0 },
            "max_entries": 2
        }),
        &entries_2d,
    );
    assert_eq!(mutant_2d, vec![1, 2]);
    assert_eq!(live_2d, HashSet::from([2, 4]));

    let pts_6 = [
        (1_u64, [10.0, 0.0]),
        (2, [0.0, 10.0]),
        (3, [5.0, 5.0]),
        (4, [4.0, 5.5]),
        (5, [11.0, 5.2]),
        (6, [3.0, 5.4]),
    ];
    let mut active_no_guard: Vec<(u64, [f64; 2])> = Vec::new();
    for &(id, pt) in &pts_6 {
        if active_no_guard
            .iter()
            .any(|&(_, ex)| ex[0] >= pt[0] && ex[1] >= pt[1])
        {
            continue;
        }
        active_no_guard.retain(|&(_, ex)| {
            !((pt[0] >= ex[0] && pt[1] >= ex[1]) && (pt[0] > ex[0] || pt[1] > ex[1]))
        });
        active_no_guard.push((id, pt));
        while active_no_guard.len() > 3 {
            let len = active_no_guard.len();
            let mut dist = vec![0.0_f64; len];
            let mut prot = vec![false; len];
            for axis in 0..2 {
                let mut order: Vec<usize> = (0..len).collect();
                order.sort_by(|&a, &b| {
                    active_no_guard[b].1[axis]
                        .total_cmp(&active_no_guard[a].1[axis])
                        .then_with(|| active_no_guard[a].0.cmp(&active_no_guard[b].0))
                });
                prot[order[0]] = true;
                let span = (active_no_guard[order[0]].1[axis]
                    - active_no_guard[order[len - 1]].1[axis])
                    .abs();
                if span > 0.0 {
                    dist[order[0]] = f64::INFINITY;
                    for k in 1..(len - 1) {
                        let idx = order[k];
                        if !dist[idx].is_infinite() {
                            dist[idx] += (active_no_guard[order[k + 1]].1[axis]
                                - active_no_guard[order[k - 1]].1[axis])
                                .abs()
                                / span;
                        }
                    }
                    let last_idx = order[len - 1];
                    if !dist[last_idx].is_infinite() {
                        dist[last_idx] += (active_no_guard[last_idx].1[axis]
                            - active_no_guard[order[len - 2]].1[axis])
                            .abs()
                            / span;
                    }
                }
            }
            let any_unprot = prot.iter().any(|&p| !p);
            let rm = must_some(
                (0..len)
                    .filter(|&i| !any_unprot || !prot[i])
                    .min_by(|&a, &b| {
                        dist[a]
                            .total_cmp(&dist[b])
                            .then_with(|| active_no_guard[b].0.cmp(&active_no_guard[a].0))
                    }),
                "no_guard remove",
            );
            active_no_guard.remove(rm);
        }
    }
    let mutant_no_guard_ids: Vec<u64> = active_no_guard.into_iter().map(|(id, _)| id).collect();
    let entries_6: Vec<(u64, u32, Value)> = pts_6
        .iter()
        .map(|&(id, p)| {
            (
                id,
                1,
                json!({
                    "number": id, "agent": 1, "leg": 1, "leg_number": id,
                    "at": 1000 + id, "files": ["answer"], "verdict": "valid",
                    "metrics": { "a": p[0], "b": p[1] }, "notes": "ok"
                }),
            )
        })
        .collect();
    let live_6 = write_snapshot_and_query_standing(
        &harness,
        json!({
            "kind": "pareto-frontier",
            "metrics": { "a": "higher", "b": "higher" },
            "max_entries": 3
        }),
        &entries_6,
    );
    assert_eq!(mutant_no_guard_ids, vec![2, 5, 6]);
    assert_eq!(live_6, HashSet::from([2, 4, 5]));
}
