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
        &["check", "-h"],
        &["check", "--help"],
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
        &["check", "--bogus"],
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
    assert_eq!(huge_verdict["status"], "invalid", "{huge_verdict}");

    std::fs::write(eval_dir.join("solution.json"), "{\"value\": 42.5}\n")
        .expect("write good solution");
    let good_out = Command::new("python3")
        .arg(&judge_script)
        .current_dir(&eval_dir)
        .output()
        .expect("run starter judge on 42.5");
    assert!(good_out.status.success());
    let good_verdict: Value = serde_json::from_slice(&good_out.stdout).expect("parse good verdict");
    assert_eq!(good_verdict["status"], "valid", "{good_verdict}");
    let measure = good_verdict["score"].as_f64().expect("score float");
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

printf 'coded-reject\n' > answer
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

printf 'queued-2\n' > answer
n8=$(submit answer) || exit 2

touch ready_live
await judged "$n8"
results > agent_results.txt
exit 1
"#])
    .starting_record("baseline")
    .judge_json(json!({
        "sandbox": "none",
        "command": r#"v=$(cat answer)
case "$v" in
  baseline) echo '{"status":"valid","score":20,"feedback":"baseline seed"}' ;;
  valid-10) echo '{"status":"valid","score":10,"feedback":"solid candidate"}' ;;
  reject-me) printf '%s\n' '{"status":"invalid","feedback":"failed check\nsecond detail line"}' ;;
  coded-reject) printf '%s\n' '{"status":"invalid","code":"bad_schema","feedback":"Traceback (most recent call last):\n  File \"check.py\", line 12\nValueError: bad schema"}' ;;
  judge-boom) echo "fatal judge crash" >&2; exit 7 ;;
  withdraw-1) echo '{"status":"valid","score":8,"feedback":"supersedes 1","withdraws":[1]}' ;;
  hold-live)
    touch "$PACKAGE/started-hold-live"
    until [ -e "$PACKAGE/open-hold-live" ]; do sleep 0.02; done
    echo '{"status":"valid","score":5,"feedback":"new record"}'
    ;;
  queued-2) echo '{"status":"valid","score":6,"feedback":"after hold"}' ;;
  *) echo '{"status":"invalid","feedback":"unexpected"}' ;;
esac"#,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 60,
        "memory_bytes": 67108864,
    }));

    let child = swarm.spawn();
    wait_for("live judging and pending submissions ready", || {
        swarm.work(1, "ready_live").exists()
            && swarm.run.join("results/1/7.json").exists()
            && swarm.events_named("submission").len() == 8
    });

    let live_out = swarm.command("results").output().expect("live results");
    assert!(
        live_out.status.success(),
        "{}",
        String::from_utf8_lossy(&live_out.stderr)
    );
    let live_text = String::from_utf8(live_out.stdout).expect("utf8");
    assert!(
        live_text.starts_with("id\tauthor\tstatus\tmeasure\tstanding\tfeedback\n"),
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
        live_text.contains("\n2\t1\tinvalid\t-\t-\tfailed check second detail line\n"),
        "{live_text}"
    );
    assert!(
        live_text.contains("\n3\t1\tinvalid (bad_schema)\t-\t-")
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
    assert!(!valid_text.contains("\tinvalid"));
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
    assert!(invalid_text.contains("\n2\t1\tinvalid\t"));
    assert!(invalid_text.contains("\n3\t1\tinvalid (bad_schema)\t"));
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
    assert!(id3_text.contains("code\tbad_schema\n"), "{id3_text}");
    assert!(id3_text.contains("files\tanswer\n"), "{id3_text}");
    assert!(
        id3_text.contains("Traceback (most recent call last):\n  File \"check.py\", line 12\nValueError: bad schema"),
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
    assert_eq!(id2_json["status"], "invalid");
    assert_eq!(id2_json["feedback"], "failed check\nsecond detail line");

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
        agent_results.starts_with("number\tverdict\tmeasure\trecord\tfeedback\n"),
        "agent bin/results must keep its existing format: {agent_results}"
    );

    let frontier_swarm = Swarm::new(&[r#"
printf '%s\n' '{"status":"valid","score":{"acc":0.9,"lat":20.0},"feedback":"fast"}' > answer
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
        frontier_text.starts_with("id\tauthor\tstatus\tmetrics\tstanding\tfeedback\n"),
        "{frontier_text}"
    );
    assert!(
        frontier_text.contains("\n1\t1\tvalid\tacc=0.9 lat=20\tfrontier\tfast\n"),
        "{frontier_text}"
    );

    let catalog_swarm = Swarm::new(&[r#"
printf '%s\n' '{"status":"valid","key":"bug/xss","feedback":"found xss"}' > answer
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
        catalog_text.starts_with("id\tauthor\tstatus\tkey\tstanding\tfeedback\n"),
        "{catalog_text}"
    );
    assert!(
        catalog_text.contains("\n1\t1\tvalid\tbug/xss\tcatalog\tfound xss\n"),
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
printf 'coded\n' > answer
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
        "command": r#"case "$(cat answer)" in
  ok) echo '{"status":"valid","score":4.5,"feedback":"good"}' ;;
  rej) echo '{"status":"invalid","feedback":"nope"}' ;;
  coded) echo '{"status":"invalid","code":"bad_fmt","feedback":"bad format"}' ;;
  err) echo "judge exploded" >&2; exit 7 ;;
  *) echo '{"status":"valid","score":3.0,"feedback":"better"}' ;;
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
    assert_eq!(val["submissions"]["invalid"], 2);
    assert_eq!(val["submissions"]["judge_fault"], 1);
    assert_eq!(val["submissions"]["withdrawn"], 0);
    assert_eq!(val["submissions"]["retracted"], 0);
    assert_eq!(val["submissions"]["invalid_codes"], json!({"bad_fmt": 1}));
    assert_eq!(
        val["submissions"]["judge_faults"],
        json!({"judge_error": 1})
    );
    assert_eq!(val["agents"][0]["model"], "model-beta");
    assert_eq!(val["agents"][0]["submissions"], 4);
    assert_eq!(val["agents"][0]["valid"], 1);
    assert_eq!(val["agents"][0]["standing"], 4.5);
    assert_eq!(val["agents"][0]["output"], "quota reached on beta");

    let frontier_swarm = Swarm::new(&[r#"
printf '%s\n' '{"status":"valid","score":{"acc":0.8,"lat":10.0},"feedback":"p1"}' > answer
n=$(submit answer) || exit 2
await judged "$n"
printf '%s\n' '{"status":"valid","score":{"acc":0.95,"lat":30.0},"feedback":"p2"}' > answer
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
printf '%s\n' '{"status":"valid","key":"finding/a","feedback":"a"}' > answer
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
        json!([{"id": 1, "key": "finding/a"}])
    );
    assert_eq!(cat_val["agents"][0]["standing"], 1);
}

#[test]
fn status_and_results_reject_torn_unflushed_live_snapshots_and_keep_ended_and_crashed_consistent() {
    let swarm = Swarm::new(&[r#"
echo 10 > answer
n=$(submit answer) || exit 2
await judged "$n"
exit 1
"#]);
    swarm.ended("agents_ended");

    let all_events = swarm.events();
    let result_event = all_events
        .iter()
        .find(|ev| ev["event"] == "result")
        .expect("result event")
        .clone();
    let end_event = all_events
        .iter()
        .find(|ev| ev["event"] == "end")
        .expect("end event")
        .clone();
    let without_result_and_end: Vec<Value> = all_events
        .iter()
        .filter(|ev| ev["event"] != "result" && ev["event"] != "end")
        .cloned()
        .collect();

    let write_events = |evs: &[Value]| {
        let body: String = evs.iter().map(|ev| format!("{ev}\n")).collect();
        std::fs::write(swarm.run.join("journal.jsonl"), body).expect("write journal");
    };

    write_events(&without_result_and_end);
    let lock_file = std::fs::File::open(&swarm.run).expect("open run dir for lock");
    lock_file.try_lock().expect("acquire exclusive run lock");

    let torn_status = swarm.command("status").output().expect("torn live status");
    assert_eq!(
        torn_status.status.code(),
        Some(1),
        "live status must retry and reject unflushed result snapshot: stdout={} stderr={}",
        String::from_utf8_lossy(&torn_status.stdout),
        String::from_utf8_lossy(&torn_status.stderr)
    );
    assert!(
        String::from_utf8_lossy(&torn_status.stderr).contains("kept changing across"),
        "{}",
        String::from_utf8_lossy(&torn_status.stderr)
    );

    let torn_results = swarm
        .command("results")
        .output()
        .expect("torn live results");
    assert_eq!(
        torn_results.status.code(),
        Some(1),
        "live results must retry and reject unflushed result snapshot: stdout={} stderr={}",
        String::from_utf8_lossy(&torn_results.stdout),
        String::from_utf8_lossy(&torn_results.stderr)
    );
    assert!(
        String::from_utf8_lossy(&torn_results.stderr).contains("kept changing across"),
        "{}",
        String::from_utf8_lossy(&torn_results.stderr)
    );

    let mut live_flushed = without_result_and_end.clone();
    live_flushed.push(result_event);
    write_events(&live_flushed);
    let ok_live_status = swarm
        .command("status")
        .output()
        .expect("flushed live status");
    assert!(
        ok_live_status.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_live_status.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ok_live_status.stdout).starts_with("run\trunning\n"),
        "{}",
        String::from_utf8_lossy(&ok_live_status.stdout)
    );
    let ok_live_results = swarm
        .command("results")
        .output()
        .expect("flushed live results");
    assert!(ok_live_results.status.success());

    write_events(&without_result_and_end);
    drop(lock_file);
    let crashed_status = swarm.command("status").output().expect("crashed status");
    assert!(
        crashed_status.status.success(),
        "{}",
        String::from_utf8_lossy(&crashed_status.stderr)
    );
    assert!(
        String::from_utf8_lossy(&crashed_status.stdout).starts_with("run\tcrashed\n"),
        "{}",
        String::from_utf8_lossy(&crashed_status.stdout)
    );
    let crashed_results = swarm.command("results").output().expect("crashed results");
    assert!(crashed_results.status.success());

    let mut ended_without_result = without_result_and_end;
    ended_without_result.push(end_event);
    write_events(&ended_without_result);
    let ended_status = swarm
        .command("status")
        .output()
        .expect("ended without result event status");
    assert!(
        ended_status.status.success(),
        "{}",
        String::from_utf8_lossy(&ended_status.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ended_status.stdout).starts_with("run\tended: agents_ended\n"),
        "{}",
        String::from_utf8_lossy(&ended_status.stdout)
    );
    let ended_results = swarm
        .command("results")
        .output()
        .expect("ended without result event results");
    assert!(ended_results.status.success());
}

#[test]
fn status_rejects_shrunk_config_agents_and_keeps_unstarted_grown_slots_stopped() {
    let swarm = Swarm::new(&[
        "exit 1",
        "exit 1",
        r#"
echo 5 > answer
n=$(submit answer) || exit 2
await judged "$n"
exit 1
"#,
    ]);
    swarm.ended("agents_ended");

    let cfg_path = swarm.run.join("config.json");
    let orig_cfg: Value = serde_json::from_str(&read(&cfg_path)).expect("read config");
    let mut shrunk_cfg = orig_cfg.clone();
    shrunk_cfg["agents"] = json!(1);
    std::fs::write(&cfg_path, shrunk_cfg.to_string()).expect("write shrunk config");

    for args in [vec![], vec!["--json"]] {
        let mut cmd = swarm.command("status");
        cmd.args(&args);
        let out = cmd.output().expect("status with shrunk agents");
        assert_eq!(
            out.status.code(),
            Some(1),
            "shrunk config.agents must be rejected for args={args:?}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("agents is 1 but the run had 3") && err.contains("never shrink"),
            "unexpected shrunk error: {err}"
        );
    }

    let live_swarm = Swarm::new(&["idle", "idle"]);
    let child = live_swarm.spawn();
    wait_for("live 2-agent start event", || {
        !live_swarm.events_named("start").is_empty()
            && live_swarm.events_named("agent_start").len() == 2
    });
    let live_cfg_path = live_swarm.run.join("config.json");
    let mut grown_cfg: Value =
        serde_json::from_str(&read(&live_cfg_path)).expect("read live config");
    grown_cfg["agents"] = json!(4);
    std::fs::write(&live_cfg_path, grown_cfg.to_string()).expect("write grown config");

    let grown_out = live_swarm
        .command("status")
        .arg("--json")
        .output()
        .expect("live status after growing config.agents");
    assert!(
        grown_out.status.success(),
        "{}",
        String::from_utf8_lossy(&grown_out.stderr)
    );
    let grown_val: Value = serde_json::from_slice(&grown_out.stdout).expect("parse grown status");
    let agents = grown_val["agents"].as_array().expect("agents array");
    assert_eq!(agents.len(), 4, "{grown_val}");
    assert_eq!(agents[0]["state"], "running", "{grown_val}");
    assert_eq!(agents[1]["state"], "running", "{grown_val}");
    assert_eq!(
        agents[2]["state"], "stopped",
        "unstarted grown slot 3 must not appear running: {grown_val}"
    );
    assert!(
        agents[2]["idle_seconds"].is_null(),
        "unstarted grown slot 3 must have null idle_seconds: {grown_val}"
    );
    assert_eq!(
        agents[3]["state"], "stopped",
        "unstarted grown slot 4 must not appear running: {grown_val}"
    );
    assert!(
        agents[3]["idle_seconds"].is_null(),
        "unstarted grown slot 4 must have null idle_seconds: {grown_val}"
    );

    signal(&child, "TERM");
    let _ = finished(child);
}
