use super::*;

#[test]
fn cli_help_version_leading_dash_matrix_and_scaffold_tmp_guards() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("the tests' directory")
        .join(format!(
            "cli-matrix-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
    let empty_cwd = root.join("empty-cwd");
    let config_dir = root.join("empty-cfg");
    std::fs::create_dir_all(&empty_cwd).expect("create empty cwd");

    let run_cli = |args: &[&str]| -> Output {
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &config_dir)
            .current_dir(&empty_cwd)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run smenos cli")
    };

    for flag in ["-V", "--version"] {
        let out = run_cli(&[flag]);
        assert_eq!(out.status.code(), Some(0), "flag {flag}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("smenos {}\n", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    }

    let help_cases: &[&[&str]] = &[
        &["-h"],
        &["--help"],
        &["auth", "-h"],
        &["auth", "--help"],
        &["auth", "login", "-h"],
        &["auth", "login", "--help"],
        &["auth", "list", "-h"],
        &["auth", "list", "--help"],
        &["auth", "remove", "-h"],
        &["auth", "remove", "--help"],
        &["init-package", "-h"],
        &["init-package", "--help"],
        &["init-package", "./pkg", "--help"],
        &["init", "-h"],
        &["init", "--help"],
        &["init", "./run", "--help"],
        &["run", "-h"],
        &["run", "--help"],
        &["continue", "-h"],
        &["continue", "--help"],
        &["drain", "-h"],
        &["drain", "--help"],
        &["status", "-h"],
        &["status", "--help"],
        &["status", "./run", "--help"],
        &["results", "-h"],
        &["results", "--help"],
        &["results", "./run", "--help"],
        &["results", "./run", "--id", "1", "--help"],
        &["test-judge", "-h"],
        &["test-judge", "--help"],
        &["test-judge", "./pkg", "--help"],
        &["stop", "-h"],
        &["stop", "--help"],
        &["extend", "-h"],
        &["extend", "--help"],
        &["modify", "-h"],
        &["modify", "--help"],
        &["replace", "-h"],
        &["replace", "--help"],
        &["agent", "-h"],
        &["agent", "--help"],
        &["agent", "run", "-h"],
        &["agent", "run", "--help"],
    ];
    for args in help_cases {
        let out = run_cli(args);
        assert_eq!(
            out.status.code(),
            Some(0),
            "help failed for {args:?}: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("usage:"),
            "expected usage on stdout for {args:?}, got {stdout:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "",
            "unexpected stderr for {args:?}"
        );
    }

    let bad_flag_cases: &[&[&str]] = &[
        &["--bogus"],
        &["init-package", "--objective=catalog"],
        &["init-package", "--bogus"],
        &["init", "--bogus"],
        &["run", "--bogus"],
        &["continue", "--bogus"],
        &["drain", "--bogus"],
        &["status", "--bogus"],
        &["results", "--bogus"],
        &["test-judge", "--bogus"],
        &["stop", "--bogus"],
        &["extend", "--bogus"],
        &["modify", "--bogus"],
        &["modify", "./r", "--bogus"],
        &["replace", "--bogus"],
        &["replace", "./r", "--bogus"],
        &["auth", "--bogus"],
        &["auth", "login", "--bogus"],
        &["auth", "list", "--bogus"],
        &["auth", "remove", "--bogus"],
        &["agent", "--bogus"],
        &["agent", "run", "--bogus"],
    ];
    for args in bad_flag_cases {
        let out = run_cli(args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, got {:?}, stdout={}, stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "",
            "unexpected stdout for {args:?}"
        );
        assert!(
            !String::from_utf8_lossy(&out.stderr).is_empty(),
            "expected error on stderr for {args:?}"
        );
    }

    let entries: Vec<_> = std::fs::read_dir(&empty_cwd)
        .expect("read empty cwd")
        .collect();
    assert!(
        entries.is_empty(),
        "CLI matrix must create zero files/dirs in CWD, found {entries:?}"
    );

    let empty_auth_list = run_cli(&["auth", "list"]);
    assert_eq!(empty_auth_list.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&empty_auth_list.stdout), "");
    let list_stderr = String::from_utf8_lossy(&empty_auth_list.stderr);
    assert!(
        list_stderr.contains("smenos auth login"),
        "expected login hint on stderr for empty auth list, got {list_stderr:?}"
    );

    let tmp_pkg = format!("/tmp/smenos-reject-pkg-{}", std::process::id());
    let _ = std::fs::remove_dir_all(&tmp_pkg);
    let bad_tmp_pkg = run_cli(&["init-package", &tmp_pkg]);
    assert_eq!(bad_tmp_pkg.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad_tmp_pkg.stderr).contains("/tmp"),
        "{}",
        String::from_utf8_lossy(&bad_tmp_pkg.stderr)
    );
    assert!(!Path::new(&tmp_pkg).exists());

    let ok_pkg = run_cli(&["init-package", "./starter-pkg"]);
    assert!(
        ok_pkg.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_pkg.stderr)
    );

    let tmp_run = format!("/tmp/smenos-reject-run-{}", std::process::id());
    let _ = std::fs::remove_dir_all(&tmp_run);
    let bad_tmp_run = run_cli(&["init", &tmp_run, "--package", "./starter-pkg"]);
    assert_eq!(bad_tmp_run.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad_tmp_run.stderr).contains("/tmp"),
        "{}",
        String::from_utf8_lossy(&bad_tmp_run.stderr)
    );
    assert!(!Path::new(&tmp_run).exists());

    let ok_run = run_cli(&["init", "./starter-run", "--package", "./starter-pkg"]);
    assert!(
        ok_run.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_run.stderr)
    );
    let run_cfg: Value =
        serde_json::from_str(&read(&empty_cwd.join("starter-run/config.json"))).expect("cfg");
    assert_eq!(run_cfg["package"], "../starter-pkg");

    let judge_script = empty_cwd.join("starter-pkg/judge/judge.py");
    let eval_dir = root.join("eval-starter");
    std::fs::create_dir_all(&eval_dir).expect("mkdir eval");
    std::fs::write(
        eval_dir.join("solution.json"),
        "{\"value\": 1.7976931348623157e+308}\n",
    )
    .expect("write huge solution");
    let huge_out = Command::new("python3")
        .arg(&judge_script)
        .current_dir(&eval_dir)
        .output()
        .expect("run starter judge on huge float");
    assert!(huge_out.status.success());
    let huge_verdict: Value = serde_json::from_slice(&huge_out.stdout).expect("parse huge verdict");
    assert_eq!(huge_verdict["valid"], false, "{huge_verdict}");

    std::fs::write(eval_dir.join("solution.json"), "{\"value\": 42.5}\n")
        .expect("write good solution");
    let good_out = Command::new("python3")
        .arg(&judge_script)
        .current_dir(&eval_dir)
        .output()
        .expect("run starter judge on 42.5");
    assert!(good_out.status.success());
    let good_verdict: Value = serde_json::from_slice(&good_out.stdout).expect("parse good verdict");
    assert_eq!(good_verdict["valid"], true, "{good_verdict}");
    let measure = good_verdict["measure"].as_f64().expect("measure float");
    assert!(
        measure.is_finite() && measure > 0.0 && measure <= 100.0,
        "{good_verdict}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn host_results_command_filters_detail_json_live_pending_and_objectives() {
    let swarm = Swarm::new(&[r#"
printf 'valid-10\n' > answer
printf 'meta\n' > notes.txt
n1=$(submit answer notes.txt) || exit 2
await judged "$n1"

printf 'reject-me\n' > answer
n2=$(submit answer) || exit 2
await judged "$n2"

printf 'preflight-boom\n' > answer
n3=$(submit answer) || exit 2
await judged "$n3"

printf 'judge-boom\n' > answer
n4=$(submit answer) || exit 2
await judged "$n4"

printf 'withdraw-1\n' > answer
n5=$(submit answer) || exit 2
await judged "$n5"

printf 'hold-live\n' > answer
n6=$(submit answer) || exit 2
await test -e "$PACKAGE/started-hold-live"

printf 'queued-1\n' > answer
n7=$(submit answer) || exit 2
await test -e "$PACKAGE/preflight-queued-1-done"
await test ! -e "$SMENOS_RUN/judge/preflight-7"

printf 'queued-2\n' > answer
n8=$(submit answer) || exit 2
await test -e "$PACKAGE/preflight-queued-2-done"
await test ! -e "$SMENOS_RUN/judge/preflight-8"

touch ready_live
await judged "$n8"
results > agent_results.txt
exit 1
"#])
    .starting_record("baseline")
    .judge_json(json!({
        "sandbox": "none",
        "preflight": {
            "command": r#"v=$(cat answer)
if [ "$v" = "preflight-boom" ]; then
  printf 'Traceback (most recent call last):\n  File "preflight.py", line 12\nValueError: bad schema\n' >&2
  exit 1
fi
if [ "$v" = "queued-1" ] || [ "$v" = "queued-2" ]; then
  touch "$PACKAGE/preflight-$v-done"
fi
exit 0"#,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
        "command": r#"v=$(cat answer)
case "$v" in
  baseline) echo '{"valid":true,"measure":20,"notes":"baseline seed"}' ;;
  valid-10) echo '{"valid":true,"measure":10,"notes":"solid candidate","spend_dollars":0.0125}' ;;
  reject-me) printf '%s\n' '{"valid":false,"notes":"failed check\nsecond detail line","spend_dollars":0.005}' ;;
  judge-boom) echo "fatal judge crash" >&2; exit 7 ;;
  withdraw-1) echo '{"valid":true,"measure":8,"notes":"supersedes 1","withdraws":[1],"spend_dollars":0.02}' ;;
  hold-live)
    touch "$PACKAGE/started-hold-live"
    until [ -e "$PACKAGE/open-hold-live" ]; do sleep 0.02; done
    echo '{"valid":true,"measure":5,"notes":"new record"}'
    ;;
  queued-2) echo '{"valid":true,"measure":6,"notes":"after hold"}' ;;
  *) echo '{"valid":false,"notes":"unexpected"}' ;;
esac"#,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 60,
        "memory_bytes": 67108864,
    }));

    let child = swarm.spawn();
    wait_for("live judging and pending submissions ready", || {
        swarm.work(1, "ready_live").exists()
            && swarm.run.join("results/1/7.json").exists()
            && !swarm.run.join("judge/preflight-8").exists()
    });

    let live_out = swarm.command("results").output().expect("live results");
    assert!(
        live_out.status.success(),
        "{}",
        String::from_utf8_lossy(&live_out.stderr)
    );
    let live_text = String::from_utf8(live_out.stdout).expect("utf8");
    assert!(
        live_text.starts_with("id\tauthor\tstatus\tmeasure\tstanding\tnotes\n"),
        "{live_text}"
    );
    assert!(
        live_text.contains("\n0\tpackage\tvalid\t20\t-\tbaseline seed\n"),
        "{live_text}"
    );
    assert!(
        live_text.contains("\n1\t1\twithdrawn\t10\t-\tsolid candidate\n"),
        "{live_text}"
    );
    assert!(
        live_text.contains("\n2\t1\trejected\t-\t-\tfailed check second detail line\n"),
        "{live_text}"
    );
    assert!(
        live_text.contains("\n3\t1\tpreflight\t-\t-")
            && live_text.contains("ValueError: bad schema"),
        "{live_text}"
    );
    assert!(
        live_text.contains("\n4\t1\tjudge_error\t-\t-") && live_text.contains("fatal judge crash"),
        "{live_text}"
    );
    assert!(
        live_text.contains("\n5\t1\tvalid\t8\trecord\tsupersedes 1\n"),
        "{live_text}"
    );
    assert!(
        live_text.contains("\n6\t1\tjudging\t-\t-\t-\n"),
        "in-flight submission 6 should show judging: {live_text}"
    );
    assert!(
        live_text.contains("\n7\t1\tretracted\t-\t-\t"),
        "auto-replaced submission 7 should show retracted: {live_text}"
    );
    assert!(
        live_text.contains("\n8\t1\tpending\t-\t-\t-\n"),
        "queued submission 8 should show pending: {live_text}"
    );

    let live_json_out = swarm
        .command("results")
        .arg("--json")
        .output()
        .expect("live results --json");
    assert!(live_json_out.status.success());
    let live_rows: Vec<Value> =
        serde_json::from_slice(&live_json_out.stdout).expect("parse live results json");
    assert_eq!(live_rows.len(), 9, "{live_rows:?}");
    assert_eq!(live_rows[6]["id"], 6);
    assert_eq!(live_rows[6]["status"], "judging");
    assert_eq!(live_rows[8]["id"], 8);
    assert_eq!(live_rows[8]["status"], "pending");

    std::fs::write(swarm.package.join("open-hold-live"), "").expect("release hold");
    let finished_out = finished(child);
    assert!(
        finished_out.status.success(),
        "{}",
        String::from_utf8_lossy(&finished_out.stderr)
    );

    let valid_out = swarm
        .command("results")
        .arg("--valid")
        .output()
        .expect("results --valid");
    assert!(valid_out.status.success());
    let valid_text = String::from_utf8(valid_out.stdout).expect("utf8");
    let valid_lines: Vec<&str> = valid_text.lines().collect();
    assert_eq!(valid_lines.len(), 5, "{valid_text}");
    assert!(valid_text.contains("\n6\t1\tvalid\t5\trecord\tnew record\n"));
    assert!(!valid_text.contains("\trejected\t"));
    assert!(!valid_text.contains("\twithdrawn\t"));

    let invalid_out = swarm
        .command("results")
        .arg("--invalid")
        .output()
        .expect("results --invalid");
    assert!(invalid_out.status.success());
    let invalid_text = String::from_utf8(invalid_out.stdout).expect("utf8");
    let invalid_lines: Vec<&str> = invalid_text.lines().collect();
    assert_eq!(invalid_lines.len(), 4, "{invalid_text}");
    assert!(invalid_text.contains("\n2\t1\trejected\t"));
    assert!(invalid_text.contains("\n3\t1\tpreflight\t"));
    assert!(invalid_text.contains("\n4\t1\tjudge_error\t"));

    let conflict = swarm
        .command("results")
        .args(["--valid", "--invalid"])
        .output()
        .expect("results --valid --invalid");
    assert_eq!(conflict.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&conflict.stderr).contains("--valid"),
        "{}",
        String::from_utf8_lossy(&conflict.stderr)
    );

    let id3_out = swarm
        .command("results")
        .args(["--id", "3"])
        .output()
        .expect("results --id 3");
    assert!(
        id3_out.status.success(),
        "{}",
        String::from_utf8_lossy(&id3_out.stderr)
    );
    let id3_text = String::from_utf8(id3_out.stdout).expect("utf8");
    assert!(id3_text.contains("id\t3\n"), "{id3_text}");
    assert!(id3_text.contains("author\t1\n"), "{id3_text}");
    assert!(
        id3_text.contains("failure_reason\tpreflight\n"),
        "{id3_text}"
    );
    assert!(id3_text.contains("files\tanswer\n"), "{id3_text}");
    assert!(
        id3_text.contains("Traceback (most recent call last):\n  File \"preflight.py\", line 12\nValueError: bad schema"),
        "expected full multi-line traceback in --id output: {id3_text}"
    );

    let id1_json_out = swarm
        .command("results")
        .args(["--id", "1", "--json"])
        .output()
        .expect("results --id 1 --json");
    assert!(id1_json_out.status.success());
    let id1_json: Value = serde_json::from_slice(&id1_json_out.stdout).expect("parse id1 json");
    assert_eq!(id1_json["id"], 1);
    assert_eq!(id1_json["author"], "1");
    assert_eq!(id1_json["status"], "withdrawn");
    assert_eq!(id1_json["withdrawn_by"], 5);
    assert_eq!(id1_json["measure"], 10.0);
    assert_eq!(id1_json["spend_dollars"], 0.0125);
    assert_eq!(id1_json["files"], json!(["answer", "notes.txt"]));

    let id7_json_out = swarm
        .command("results")
        .args(["--id", "7", "--json"])
        .output()
        .expect("results --id 7 --json");
    assert!(id7_json_out.status.success());
    let id7_json: Value = serde_json::from_slice(&id7_json_out.stdout).expect("parse id7 json");
    assert_eq!(id7_json["status"], "retracted");
    assert_eq!(id7_json["replaced_by"], 8);

    let id2_json_out = swarm
        .command("results")
        .args(["--id", "2", "--json"])
        .output()
        .expect("results --id 2 --json");
    assert!(id2_json_out.status.success());
    let id2_json: Value = serde_json::from_slice(&id2_json_out.stdout).expect("parse id2 json");
    assert_eq!(id2_json["failure_reason"], "rejected");
    assert_eq!(id2_json["notes"], "failed check\nsecond detail line");
    assert_eq!(id2_json["spend_dollars"], 0.005);

    let missing_out = swarm
        .command("results")
        .args(["--id", "999"])
        .output()
        .expect("results --id 999");
    assert_eq!(missing_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing_out.stderr).contains("999"),
        "{}",
        String::from_utf8_lossy(&missing_out.stderr)
    );

    let agent_results = read(&swarm.work(1, "agent_results.txt"));
    assert!(
        agent_results.starts_with("number\tverdict\tmeasure\trecord\tnotes\n"),
        "agent bin/results must keep its existing format: {agent_results}"
    );

    let frontier_swarm = Swarm::new(&[r#"
printf '%s\n' '{"valid":true,"metrics":{"acc":0.9,"lat":20.0},"notes":"fast"}' > answer
n=$(submit answer) || exit 2
await judged "$n"
exit 1
"#])
    .judge_metrics(json!({"acc": "higher", "lat": "lower"}));
    frontier_swarm.ended("agents_ended");
    let frontier_out = frontier_swarm
        .command("results")
        .output()
        .expect("frontier results");
    assert!(frontier_out.status.success());
    let frontier_text = String::from_utf8(frontier_out.stdout).expect("utf8");
    assert!(
        frontier_text.starts_with("id\tauthor\tstatus\tmetrics\tstanding\tnotes\n"),
        "{frontier_text}"
    );
    assert!(
        frontier_text.contains("\n1\t1\tvalid\tacc=0.9 lat=20\tfrontier\tfast\n"),
        "{frontier_text}"
    );

    let catalog_swarm = Swarm::new(&[r#"
printf '%s\n' '{"valid":true,"dedup_key":"bug/xss","tags":{"sev":"high"},"notes":"found xss"}' > answer
n=$(submit answer) || exit 2
await judged "$n"
exit 1
"#])
    .judge_collection();
    catalog_swarm.ended("agents_ended");
    let catalog_out = catalog_swarm
        .command("results")
        .output()
        .expect("catalog results");
    assert!(catalog_out.status.success());
    let catalog_text = String::from_utf8(catalog_out.stdout).expect("utf8");
    assert!(
        catalog_text.starts_with("id\tauthor\tstatus\tdedup_key\ttags\tstanding\tnotes\n"),
        "{catalog_text}"
    );
    assert!(
        catalog_text.contains("\n1\t1\tvalid\tbug/xss\tsev=high\tcatalog\tfound xss\n"),
        "{catalog_text}"
    );

    let journal_path = catalog_swarm.run.join("journal.jsonl");
    let orig_journal = read(&journal_path);

    let bad_spend_journal = orig_journal.replace(
        r#""event":"result","#,
        r#""event":"result","judge_spend_dollars":-0.5,"#,
    );
    std::fs::write(&journal_path, &bad_spend_journal).expect("write negative judge_spend");
    let bad_spend_out = catalog_swarm
        .command("results")
        .output()
        .expect("results negative judge_spend");
    assert_eq!(bad_spend_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad_spend_out.stderr).contains("judge_spend_dollars"),
        "{}",
        String::from_utf8_lossy(&bad_spend_out.stderr)
    );

    let zero_sub_journal = format!(
        "{orig_journal}{}\n",
        json!({"event": "submission", "at": 1, "agent": 1, "leg": 1, "leg_number": 1, "number": 0})
    );
    std::fs::write(&journal_path, &zero_sub_journal).expect("write zero submission");
    let zero_sub_out = catalog_swarm
        .command("results")
        .output()
        .expect("results number 0");
    assert_eq!(zero_sub_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&zero_sub_out.stderr).contains("number 0"),
        "{}",
        String::from_utf8_lossy(&zero_sub_out.stderr)
    );

    let dup_sub_journal = format!(
        "{orig_journal}{}\n",
        json!({"event": "submission", "at": 1, "agent": 1, "leg": 1, "leg_number": 1, "number": 1})
    );
    std::fs::write(&journal_path, &dup_sub_journal).expect("write dup submission");
    let dup_sub_out = catalog_swarm
        .command("results")
        .output()
        .expect("results duplicate submission");
    assert_eq!(dup_sub_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&dup_sub_out.stderr).contains("duplicate submission"),
        "{}",
        String::from_utf8_lossy(&dup_sub_out.stderr)
    );

    let zero_leg_journal = format!(
        "{orig_journal}{}\n",
        json!({"event": "submission", "at": 1, "agent": 1, "leg": 0, "leg_number": 1, "number": 2})
    );
    std::fs::write(&journal_path, &zero_leg_journal).expect("write zero leg");
    let zero_leg_out = catalog_swarm
        .command("results")
        .output()
        .expect("results zero leg");
    assert_eq!(zero_leg_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&zero_leg_out.stderr).contains("zero leg"),
        "{}",
        String::from_utf8_lossy(&zero_leg_out.stderr)
    );

    let missing_agent_journal = format!(
        "{orig_journal}{}\n",
        json!({"event": "submission", "at": 1, "number": 2})
    );
    std::fs::write(&journal_path, &missing_agent_journal).expect("write missing agent");
    let missing_agent_out = catalog_swarm
        .command("results")
        .output()
        .expect("results missing agent");
    assert_eq!(missing_agent_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing_agent_out.stderr).contains("missing field `agent`"),
        "{}",
        String::from_utf8_lossy(&missing_agent_out.stderr)
    );
    std::fs::write(&journal_path, &orig_journal).expect("restore journal");
}

#[test]
fn enriched_status_telemetry_multipart_batons_failures_and_agent_models() {
    let swarm = Swarm::new(&[r#"
printf 'ok\n' > answer
n=$(submit answer) || exit 2
await judged "$n"
printf 'rej\n' > answer
n=$(submit answer) || exit 2
await judged "$n"
printf 'pre\n' > answer
n=$(submit answer) || exit 2
await judged "$n"
printf 'err\n' > answer
n=$(submit answer) || exit 2
await judged "$n"
echo "agent crash detail" >&2
exit 1
"#])
    .with("model", json!("model-alpha"))
    .judge_json(json!({
        "sandbox": "none",
        "preflight": {
            "command": r#"if [ "$(cat answer)" = "pre" ]; then echo "bad preflight" >&2; exit 1; fi"#,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
        "command": r#"case "$(cat answer)" in
  ok) echo '{"valid":true,"measure":4.5,"notes":"good"}' ;;
  rej) echo '{"valid":false,"notes":"nope"}' ;;
  err) echo "judge exploded" >&2; exit 7 ;;
  *) echo '{"valid":true,"measure":3.0,"notes":"better"}' ;;
esac"#,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 60,
        "memory_bytes": 67108864,
    }));
    swarm.ended("agents_ended");

    let mut journal_lines: Vec<Value> = swarm.events();
    let start_at = journal_lines[0]["at"].as_u64().expect("start at");
    let shifted_part1_end = start_at + 120;
    for ev in &mut journal_lines {
        if ev["event"] == "end" {
            ev["at"] = json!(shifted_part1_end);
        }
    }
    let part2_start = shifted_part1_end + 300;
    journal_lines.push(json!({
        "event": "start",
        "at": part2_start,
        "part": 2,
        "ends_at": part2_start + 1800,
        "budget_dollars": BUDGET_DOLLARS,
        "agents": 1,
        "isolated": false,
        "sandbox": "none",
        "agent_epochs": [{
            "agent": 1,
            "model": "model-beta",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        }],
    }));
    journal_lines.push(json!({
        "event": "agent_start",
        "at": part2_start + 1,
        "agent": 1,
        "leg": 1,
    }));
    journal_lines.push(json!({
        "event": "agent_exit",
        "at": part2_start + 24,
        "agent": 1,
        "exit": 3,
        "then": "usage_limit",
        "output_last_line": "quota reached on beta",
    }));
    journal_lines.push(json!({
        "event": "end",
        "at": part2_start + 24,
        "reason": "usage_limit",
        "spend_dollars": 0.0,
        "output_last_line": "quota reached on beta",
    }));
    let rewritten = journal_lines
        .iter()
        .map(|ev| format!("{ev}\n"))
        .collect::<String>();
    std::fs::write(swarm.run.join("journal.jsonl"), rewritten).expect("write multipart journal");

    let human = swarm.status();
    assert!(
        human.contains("\ntime\tpart 2 · 0.4 / 30.0 min (total 2.4 min)\n"),
        "expected part 2 cumulative time line: {human}"
    );
    assert!(
        human.contains(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n"
        ),
        "expected model column in status header: {human}"
    );
    assert!(
        human.contains("\n1\t-\tmodel-beta\tended: usage limit\t"),
        "expected updated model in agent row: {human}"
    );

    let json_out = swarm
        .command("status")
        .arg("--json")
        .output()
        .expect("status --json");
    assert!(json_out.status.success());
    let val: Value = serde_json::from_slice(&json_out.stdout).expect("parse status json");
    assert_eq!(val["part"], 2);
    assert_eq!(val["part_elapsed_seconds"], 24);
    assert_eq!(val["total_elapsed_seconds"], 144);
    assert_eq!(val["part_limit_seconds"], 1800);
    assert!(val.get("remaining_seconds").is_none());
    assert_eq!(val["last_error"], "quota reached on beta");
    assert_eq!(val["submissions"]["settled"], 4);
    assert_eq!(val["submissions"]["pending"], 0);
    assert_eq!(val["submissions"]["valid"], 1);
    assert_eq!(val["submissions"]["invalid"], 3);
    assert_eq!(val["submissions"]["withdrawn"], 0);
    assert_eq!(val["submissions"]["retracted"], 0);
    assert_eq!(
        val["submissions"]["failure_reasons"],
        json!({"rejected": 1, "preflight": 1, "judge_error": 1})
    );
    assert_eq!(val["agents"][0]["model"], "model-beta");
    assert_eq!(val["agents"][0]["submissions"], 4);
    assert_eq!(val["agents"][0]["valid"], 1);
    assert_eq!(val["agents"][0]["standing"], 4.5);
    assert_eq!(val["agents"][0]["output"], "quota reached on beta");

    let frontier_swarm = Swarm::new(&[r#"
printf '%s\n' '{"valid":true,"metrics":{"acc":0.8,"lat":10.0},"notes":"p1"}' > answer
n=$(submit answer) || exit 2
await judged "$n"
printf '%s\n' '{"valid":true,"metrics":{"acc":0.95,"lat":30.0},"notes":"p2"}' > answer
n=$(submit answer) || exit 2
await judged "$n"
idle
"#])
    .judge_metrics(json!({"acc": "higher", "lat": "lower"}));
    let child = frontier_swarm.spawn();
    wait_for("both frontier results settled", || {
        frontier_swarm.run.join("results/1/2.json").exists()
    });
    let live_frontier_out = frontier_swarm
        .command("status")
        .arg("--json")
        .output()
        .expect("live frontier status --json");
    assert!(live_frontier_out.status.success());
    let live_frontier: Value =
        serde_json::from_slice(&live_frontier_out.stdout).expect("parse live frontier json");
    assert!(live_frontier["remaining_seconds"].is_u64());
    assert_eq!(live_frontier["objective"]["frontier_count"], 2);
    assert_eq!(
        live_frontier["objective"]["frontier"],
        json!([
            {"id": 1, "metrics": {"acc": 0.8, "lat": 10.0}},
            {"id": 2, "metrics": {"acc": 0.95, "lat": 30.0}},
        ])
    );
    assert_eq!(live_frontier["agents"][0]["standing"], 2);
    assert!(live_frontier["agents"][0]["output"].is_null());
    signal(&child, "TERM");
    let _ = finished(child);

    let catalog_swarm = Swarm::new(&[r#"
printf '%s\n' '{"valid":true,"dedup_key":"finding/a","tags":{"sev":"high"},"notes":"a"}' > answer
n=$(submit answer) || exit 2
await judged "$n"
exit 1
"#])
    .judge_collection();
    catalog_swarm.ended("agents_ended");
    let cat_out = catalog_swarm
        .command("status")
        .arg("--json")
        .output()
        .expect("catalog status --json");
    assert!(cat_out.status.success());
    let cat_val: Value = serde_json::from_slice(&cat_out.stdout).expect("parse catalog json");
    assert_eq!(cat_val["objective"]["catalog_count"], 1);
    assert_eq!(
        cat_val["objective"]["catalog"],
        json!([{"id": 1, "dedup_key": "finding/a", "tags": {"sev": "high"}}])
    );
    assert_eq!(cat_val["agents"][0]["standing"], 1);
}
