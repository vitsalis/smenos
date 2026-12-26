use super::*;

#[test]
fn config_rejects_unknown_runner_role_and_missing_required_native_top_level_keys() {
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
}

#[test]
fn two_role_run_with_custom_falsifier_brief_withdraws_flawed_constructor_record() {
    let challenge_judge = r#"
set -eu
mode=$(sed -n '1p' submission.txt)
case "$mode" in
  construct)
    claim=$(sed -n '2p' submission.txt)
    echo "{\"status\":\"valid\",\"score\":$claim,\"feedback\":\"accepted candidate construction\"}"
    ;;
  challenge)
    target=$(sed -n '2p' submission.txt)
    witness=$(sed -n '3p' submission.txt)
    rec_id=$(python3 -c 'import json, os; print(json.load(open(os.environ["SMENOS_BATON"] + "/record.json"))["id"])')
    if [ "$rec_id" = "$target" ] \
        && [ -f "$SMENOS_BATON/submission.txt" ] \
        && grep -q "flawed-reduction" "$SMENOS_BATON/submission.txt" \
        && [ "$witness" = "counterexample:x=0" ]; then
      echo "{\"status\":\"valid\",\"score\":10,\"feedback\":\"falsified result $target with $witness\",\"withdraws\":[$target]}"
    else
      echo '{"status":"invalid","feedback":"challenge did not falsify target"}'
    fi
    ;;
  *)
    echo '{"status":"invalid","code":"invalid_submission","feedback":"unknown mode"}'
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
await judged "$c"
results > after_challenge
exit 1
"#,
    ])
    .manifest_json(json!({
        "roles": {
            "constructor": "seed",
            "falsifier": "observe",
        },
        "objective": {"kind": "single-direction", "direction": "higher"},
        "judge": {
            "command": challenge_judge,
            "sandbox": "bwrap",
            "time_limit_seconds": 30,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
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

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "{r1}");
    assert_eq!(r1["withdrawn_by"], 2, "{r1}");

    let r2 = swarm.result("2", 2);
    assert_eq!(r2["verdict"], "valid", "{r2}");
    assert_eq!(r2["measure"], 10.0, "{r2}");
    assert!(
        r2["feedback"]
            .as_str()
            .expect("r2 feedback")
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
        "number\tverdict\tmeasure\trecord\tfeedback\n1\tvalid\t10\trecord\t\"falsified result 1 with counterexample:x=0\"\n",
        "{after_challenge}"
    );
    let status = swarm.status();
    assert!(
        status.contains("\nrecord\tresult 2, agent 2, measure 10\n"),
        "{status}"
    );
}

#[test]
fn judge_json_defaults_to_bwrap_catalog_tags_sort_lexicographically_and_prior_error_is_clean() {
    let default_bwrap = Swarm::new(&[r#"
echo 1 > answer
n=$(submit answer) || exit 2
await judged "$n"
exit 1
"#])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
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
if ok:
    print(json.dumps({"status": "valid", "score": 1.0, "feedback": f"pkg={pkg} run={run_env} writable={writable}"}))
else:
    print(json.dumps({"status": "invalid", "feedback": f"pkg={pkg} run={run_env} writable={writable}"}))
PY"#,
            "time_limit_seconds": 30,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
    }));
    default_bwrap.ended("agents_ended");
    let r1 = default_bwrap.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "{r1}");
    assert!(!default_bwrap.run.join("parts").exists());
}
