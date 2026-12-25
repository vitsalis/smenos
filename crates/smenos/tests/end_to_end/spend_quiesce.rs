use super::*;

#[test]
fn per_epoch_pricing_and_model_attribution_across_continue_and_replace() {
    let continue_swarm = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
  printf '{"event":"model","input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
  exit 1
  ;;
2)
  printf '{"event":"model","input_tokens":500000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
  idle
  ;;
esac"#])
    .with("model", json!("model-v1"))
    .with("budget_dollars", json!(10.0))
    .with(
        "prices",
        json!({"input": 1.0, "cached_input": 0.5, "output": 2.0}),
    );

    continue_swarm.ended("agents_ended");
    assert_eq!(continue_swarm.end()["spend_dollars"], 1.0);
    assert_eq!(
        continue_swarm.events_named("start")[0]["agent_epochs"],
        json!([{
            "agent": 1,
            "model": "model-v1",
            "prices": {"input": 1.0, "cached_input": 0.5, "output": 2.0},
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        }])
    );

    let continue_swarm = continue_swarm
        .with("model", json!("model-v2"))
        .with("budget_dollars", json!(6.0))
        .with(
            "prices",
            json!({"input": 10.0, "cached_input": 5.0, "output": 20.0}),
        );
    continue_swarm.config_write();
    let status_before_part2 = continue_swarm.status();
    assert!(
        status_before_part2.contains("\nspend\t$1.00 / $10.00\n"),
        "editing config.json before continue must not reprice Part 1: {status_before_part2}"
    );

    continue_swarm.continued("budget");
    assert_eq!(continue_swarm.last_end()["spend_dollars"], 6.0);
    assert_eq!(
        continue_swarm.events_named("start")[1]["agent_epochs"],
        json!([{
            "agent": 1,
            "model": "model-v2",
            "prices": {"input": 10.0, "cached_input": 5.0, "output": 20.0},
            "input_tokens": 1000000,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        }])
    );
    let status_after_part2 = continue_swarm.status();
    assert!(
        status_after_part2.contains("\nspend\t$6.00 / $6.00\n"),
        "{status_after_part2}"
    );
    assert!(
        status_after_part2.contains("\n1\t-\tmodel-v2\tstopped\t2\t$6.00\t"),
        "{status_after_part2}"
    );

    let replace_swarm = Swarm::new(&[r#"
echo start >> starts
if [ ! -e "$ROOT/part2" ]; then
  printf '{"event":"model","input_tokens":1000000,"cached_input_tokens":500000,"output_tokens":250000}\n' >> "$session/journal.jsonl"
  exit 1
elif [ ! -e "$ROOT/part3" ]; then
  printf '{"event":"model","input_tokens":250000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
  exit 1
else
  printf '{"event":"model","input_tokens":100000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
  exit 1
fi"#])
    .with("model", json!("model-a"))
    .with("budget_dollars", json!(20.0))
    .with(
        "prices",
        json!({"input": 2.0, "cached_input": 1.0, "output": 4.0}),
    );

    replace_swarm.ended("agents_ended");
    assert_eq!(replace_swarm.end()["spend_dollars"], 2.5);

    let replace_swarm = replace_swarm
        .with("model", json!("model-b"))
        .with("budget_dollars", json!(20.0))
        .with(
            "prices",
            json!({"input": 20.0, "cached_input": 10.0, "output": 40.0}),
        );
    replace_swarm.config_write();
    replace_swarm.replace(1);

    let replaced_events = replace_swarm.events_named("agent_replaced");
    assert_eq!(replaced_events.len(), 1);
    assert_eq!(replaced_events[0]["agent"], 1);
    assert!(replaced_events[0].get("session").is_none());
    assert!(!replace_swarm.run.join("replaced").exists());
    assert_eq!(replaced_events[0]["model"], "model-a");
    assert_eq!(
        replaced_events[0]["prices"],
        json!({"input": 2.0, "cached_input": 1.0, "output": 4.0})
    );
    assert_eq!(replaced_events[0]["input_tokens"], 1000000);
    assert_eq!(replaced_events[0]["cached_input_tokens"], 500000);
    assert_eq!(replaced_events[0]["output_tokens"], 250000);
    assert_eq!(replaced_events[0]["dollars"], 2.5);

    let status_after_replace = replace_swarm.status();
    assert!(
        status_after_replace.contains("\nspend\t$2.50 / $20.00\n"),
        "replaced session must freeze at Model A prices: {status_after_replace}"
    );

    std::fs::write(replace_swarm.root.join("part2"), "").expect("mark part2");
    replace_swarm.continued("agents_ended");
    assert_eq!(replace_swarm.last_end()["spend_dollars"], 7.5);
    let status_part2 = replace_swarm.status();
    assert!(
        status_part2.contains("\nspend\t$7.50 / $20.00\n"),
        "{status_part2}"
    );
    assert!(
        status_part2.contains("\n1\t-\tmodel-b\tended: exit 1 after 0 restarts\t2\t$7.50\t"),
        "{status_part2}"
    );

    std::fs::write(replace_swarm.root.join("part3"), "").expect("mark part3");
    let replace_swarm = replace_swarm.with(
        "prices",
        json!({"input": 50.0, "cached_input": 25.0, "output": 100.0}),
    );
    replace_swarm.continued("agents_ended");
    assert_eq!(replace_swarm.last_end()["spend_dollars"], 12.5);

    let replace_swarm = replace_swarm.with("model", json!("model-c")).with(
        "prices",
        json!({"input": 100.0, "cached_input": 50.0, "output": 200.0}),
    );
    replace_swarm.config_write();
    replace_swarm.replace(1);
    let replaced_events = replace_swarm.events_named("agent_replaced");
    assert_eq!(replaced_events.len(), 2);
    assert!(replaced_events[1].get("session").is_none());
    assert!(!replace_swarm.run.join("replaced").exists());
    assert_eq!(replaced_events[1]["model"], "model-b");
    assert_eq!(
        replaced_events[1]["prices"],
        json!({"input": 50.0, "cached_input": 25.0, "output": 100.0})
    );
    assert_eq!(replaced_events[1]["input_tokens"], 350000);
    assert_eq!(replaced_events[1]["dollars"], 10.0);

    let status_after_second_replace = replace_swarm.status();
    assert!(
        status_after_second_replace.contains("\nspend\t$12.50 / $20.00\n"),
        "{status_after_second_replace}"
    );
}

#[test]
fn optional_judge_spend_dollars_reporting_recheck_and_strict_validation() {
    let swarm = Swarm::new(&[r#"
printf '{"event":"model","input_tokens":500000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
for payload in \
  '{"valid":true,"dedup_key":"bug/one","notes":"valid one","spend_dollars":0.25}' \
  '{"valid":false,"notes":"sci fail","spend_dollars":0.15}' \
  '{"valid":false,"failure_reason":"judge_refusal","notes":"refused","spend_dollars":0.05}' \
  '{"valid":false,"failure_reason":"invalid_submission","notes":"bad fmt","spend_dollars":0.04}' \
  '{"valid":true,"dedup_key":"bug/one","notes":"dup","spend_dollars":0.20}' \
  '{"valid":true,"dedup_key":"bug/bad-w","notes":"bad w","withdraws":[999],"spend_dollars":0.11}' \
  '{"valid":true,"dedup_key":"bug/free","notes":"no spend"}'; do
  printf '%s\n' "$payload" > answer
  n=$(submit answer)
  await judged "$n"
done
exit 1"#])
    .judge_collection()
    .starting_record(r#"{"valid":true,"dedup_key":"bug/seed","notes":"seed","spend_dollars":0.10}"#)
    .with("budget_dollars", json!(1.0));

    swarm.ended("agents_ended");
    assert_eq!(swarm.end()["spend_dollars"], 0.5);

    for (author, number) in [
        ("package", 0),
        ("1", 1),
        ("1", 2),
        ("1", 3),
        ("1", 4),
        ("1", 5),
        ("1", 6),
        ("1", 7),
    ] {
        let on_disk = swarm.result(author, number);
        assert!(
            on_disk.get("spend_dollars").is_none() && on_disk.get("judge_spend_dollars").is_none(),
            "result file {author}/{number}.json must keep existing schema: {on_disk}"
        );
    }

    let result_events = swarm.events_named("result");
    assert_eq!(result_events.len(), 8);
    let expected_spends = [
        (0, Some(0.10)),
        (1, Some(0.25)),
        (2, Some(0.15)),
        (3, Some(0.05)),
        (4, Some(0.04)),
        (5, Some(0.20)),
        (6, Some(0.11)),
        (7, None),
    ];
    for (number, expected) in expected_spends {
        let ev = result_events
            .iter()
            .find(|event| event["number"] == number)
            .expect("result event");
        match expected {
            Some(dollars) => {
                let actual = ev["judge_spend_dollars"]
                    .as_f64()
                    .unwrap_or_else(|| panic!("missing judge_spend_dollars on R-{number}: {ev}"));
                assert!(
                    (actual - dollars).abs() < 1e-9,
                    "R-{number}: expected {dollars}, got {actual}"
                );
            }
            None => {
                assert!(
                    ev.get("judge_spend_dollars").is_none(),
                    "R-{number} must omit judge_spend_dollars: {ev}"
                );
            }
        }
    }

    let status = swarm.status();
    assert!(
        status.contains("\nspend\t$0.50 / $1.00\njudge_spend\t$0.90\n"),
        "judge_spend must print immediately after spend and separately from worker spend: {status}"
    );

    let recheck_cmd = r#"python3 - <<'PY'
import json, os, sys
with open(os.environ["SMENOS_JUDGMENT"]) as f:
    j = json.load(f)
assert "spend_dollars" not in j, f"SMENOS_JUDGMENT must omit spend_dollars: {j}"
mode = open("answer").read().strip().split()[0]
if mode == "identity":
    print(json.dumps(j))
elif mode == "additive":
    j["spend_dollars"] = 0.15
    print(json.dumps(j))
elif mode == "fail-recheck":
    sys.stderr.write("recheck boom\n")
    sys.exit(7)
else:
    print(json.dumps(j))
PY"#;

    let recheck_judge_cmd = r#"set -f; set -- $(cat answer)
mode=$1; gate=$2; measure=$3
touch "$PACKAGE/started-$gate"
until [ -e "$PACKAGE/open-$gate" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":$measure,\"notes\":\"$mode\",\"spend_dollars\":0.30}""#;

    let recheck_swarm = Swarm::new(&[r#"
echo 'first g1 10' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g1"
echo 'identity g2 8' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g2"
echo 'additive g3 7' > answer; submit answer > /dev/null
await test -e "$PACKAGE/started-g3"
echo 'fail-recheck g4 6' > answer; submit answer > /dev/null
await judged 4
exit 1"#])
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "sandbox": "none",
        "command": recheck_judge_cmd,
        "recheck": {
            "command": recheck_cmd,
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));

    let recheck_child = recheck_swarm.spawn();
    wait_for("subs 1 and 2 judging in parallel", || {
        recheck_swarm.package.join("started-g1").exists()
            && recheck_swarm.package.join("started-g2").exists()
    });
    std::fs::write(recheck_swarm.package.join("open-g1"), "").expect("open g1");
    wait_for("sub 1 settled and sub 3 judging", || {
        recheck_swarm.run.join("results/1/1.json").exists()
            && recheck_swarm.package.join("started-g3").exists()
    });
    std::fs::write(recheck_swarm.package.join("open-g2"), "").expect("open g2");
    wait_for("sub 2 settled and sub 4 judging", || {
        recheck_swarm.run.join("results/1/2.json").exists()
            && recheck_swarm.package.join("started-g4").exists()
    });
    std::fs::write(recheck_swarm.package.join("open-g3"), "").expect("open g3");
    wait_for("sub 3 settled", || {
        recheck_swarm.run.join("results/1/3.json").exists()
    });
    std::fs::write(recheck_swarm.package.join("open-g4"), "").expect("open g4");
    let recheck_out = finished(recheck_child);
    assert!(
        recheck_out.status.success(),
        "{}",
        String::from_utf8_lossy(&recheck_out.stderr)
    );
    let rechecked_numbers: Vec<u64> = recheck_swarm
        .events_named("recheck")
        .iter()
        .map(|e| e["number"].as_u64().expect("recheck number"))
        .collect();
    assert_eq!(rechecked_numbers, vec![2, 3, 4]);

    let recheck_results = recheck_swarm.events_named("result");
    let spend_of = |number: u64| -> f64 {
        recheck_results
            .iter()
            .find(|e| e["number"] == number)
            .expect("result event")["judge_spend_dollars"]
            .as_f64()
            .unwrap_or_else(|| panic!("missing judge_spend_dollars on R-{number}"))
    };
    assert!((spend_of(1) - 0.30).abs() < 1e-9);
    assert!(
        (spend_of(2) - 0.30).abs() < 1e-9,
        "identity recheck must not double-count command spend: {}",
        spend_of(2)
    );
    assert!(
        (spend_of(3) - 0.45).abs() < 1e-9,
        "additive recheck must sum command and recheck spend: {}",
        spend_of(3)
    );
    assert_eq!(
        recheck_swarm.result("1", 4)["failure_reason"],
        "judge_error"
    );
    assert!(
        (spend_of(4) - 0.30).abs() < 1e-9,
        "failed recheck must preserve command spend: {}",
        spend_of(4)
    );
    let recheck_status = recheck_swarm.status();
    assert!(
        recheck_status.contains("\nspend\t$0.00 / $10.00\njudge_spend\t$1.35\n"),
        "{recheck_status}"
    );

    let invalid_spend_swarm = Swarm::new(&[r#"
for payload in \
  '{"valid":true,"measure":10,"notes":"seed"}' \
  '{"valid":true,"measure":5,"notes":"neg","withdraws":[1],"spend_dollars":-0.01}' \
  '{"valid":true,"measure":5,"notes":"str","withdraws":[1],"spend_dollars":"0.5"}' \
  '{"valid":true,"measure":5,"notes":"null","withdraws":[1],"spend_dollars":null}' \
  '{"valid":true,"measure":5,"notes":"bool","withdraws":[1],"spend_dollars":true}' \
  '{"valid":true,"measure":5,"notes":"inf","withdraws":[1],"spend_dollars":1e400}'; do
  printf '%s\n' "$payload" > answer
  n=$(submit answer)
  await judged "$n"
done
exit 1"#])
    .judge_json(json!({
        "sandbox": "none",
        "command": "cat answer",
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));

    invalid_spend_swarm.ended("agents_ended");
    assert_eq!(invalid_spend_swarm.result("1", 1)["verdict"], "valid");
    for number in 2..=6 {
        let res = invalid_spend_swarm.result("1", number);
        assert_eq!(res["verdict"], "invalid", "R-{number}: {res}");
        assert_eq!(res["failure_reason"], "judge_error", "R-{number}: {res}");
        let ev = invalid_spend_swarm
            .events_named("result")
            .into_iter()
            .find(|e| e["number"] == number)
            .expect("result event");
        assert!(
            ev.get("judge_spend_dollars").is_none(),
            "R-{number} must not record invalid spend: {ev}"
        );
    }
    let invalid_status = invalid_spend_swarm.status();
    assert!(
        !invalid_status.contains("judge_spend"),
        "status must omit judge_spend when no judge reported valid spend: {invalid_status}"
    );
}

#[test]
fn part_snapshots_epoch_spend_adversarial_hardening() {
    let wrap_budget = Swarm::new(&[r#"
printf '{"event":"model","input_tokens":18446744073709551615,"cached_input_tokens":0,"output_tokens":0}\n{"event":"model","input_tokens":1,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
idle"#])
    .with("sandbox", json!("bwrap"))
    .with("budget_dollars", json!(10.0));
    wrap_budget.ended("budget");
    let wrap_rejected = wrap_budget.events_named("agent_journal_rejected");
    assert!(
        wrap_rejected.iter().any(|event| {
            event["error"]
                .as_str()
                .is_some_and(|message| message.contains("overflow"))
        }),
        "expected overflow rejection event: {wrap_rejected:?}"
    );

    let wrap_cached = Swarm::new(&[r#"
printf '{"event":"model","input_tokens":18446744073709551615,"cached_input_tokens":100,"output_tokens":0}\n{"event":"model","input_tokens":1,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
exit 1"#])
    .with("sandbox", json!("bwrap"))
    .with(
        "prices",
        json!({"input": 0.0, "cached_input": 0.0, "output": 0.0}),
    );
    wrap_cached.ended("agents_ended");
    assert!(
        wrap_cached
            .events_named("agent_journal_rejected")
            .iter()
            .any(|event| {
                event["error"]
                    .as_str()
                    .is_some_and(|message| message.contains("overflow"))
            }),
        "{:?}",
        wrap_cached.events_named("agent_journal_rejected")
    );
    assert!(wrap_cached.status().contains("\nspend\t$0.00 / $10.00\n"));

    let huge_price = Swarm::new(&[r#"
printf '{"event":"model","input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
idle"#])
    .with(
        "prices",
        json!({"input": 1e308, "cached_input": 0.0, "output": 0.0}),
    );
    let huge_out = huge_price.finish();
    assert_eq!(
        huge_out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&huge_out.stderr)
    );
    let huge_stderr = String::from_utf8_lossy(&huge_out.stderr);
    assert!(
        huge_stderr.starts_with("smenos: ") && !huge_stderr.contains("panicked"),
        "{huge_stderr}"
    );
    let huge_status = huge_price.command("status").output().expect("run status");
    assert_eq!(huge_status.status.code(), Some(1));
    assert!(
        !String::from_utf8_lossy(&huge_status.stdout).contains("inf"),
        "{}",
        String::from_utf8_lossy(&huge_status.stdout)
    );
    let huge_status_err = String::from_utf8_lossy(&huge_status.stderr);
    assert!(
        huge_status_err.starts_with("smenos: ") && !huge_status_err.contains("panicked"),
        "{huge_status_err}"
    );

    let dual_overflow = Swarm::new(&["exit 1", "exit 1"]);
    dual_overflow.ended_failed("agents_ended");
    let mut journal_text = read(&dual_overflow.run.join("journal.jsonl"));
    journal_text.push_str(&format!(
        "{}\n{}\n",
        json!({"event": "agent_replaced", "at": 2000, "agent": 1, "dollars": 1e308}),
        json!({"event": "agent_replaced", "at": 2001, "agent": 2, "dollars": 1e308}),
    ));
    std::fs::write(dual_overflow.run.join("journal.jsonl"), journal_text)
        .expect("append huge replaced events");
    for subcommand in ["status", "continue", "drain"] {
        let out = dual_overflow
            .command(subcommand)
            .stdin(Stdio::null())
            .output()
            .expect("run subcommand");
        assert_eq!(
            out.status.code(),
            Some(1),
            "{subcommand}: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("inf"),
            "{subcommand}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.starts_with("smenos: ") && !err.contains("panicked"),
            "{subcommand}: {err}"
        );
    }

    let prompt_drain_swarm = Swarm::new(&["exit 1"]);
    let brief_path = prompt_drain_swarm.brief("drain-brief.md", b"Drain brief.\n");
    let prompt_drain_swarm = prompt_drain_swarm.with(
        "agents",
        json!([{ "name": "worker", "count": 1, "brief": &brief_path }]),
    );
    prompt_drain_swarm.ended_failed("agents_ended");
    let secret_brief = prompt_drain_swarm.root.join("secret-brief.txt");
    std::fs::write(&secret_brief, "BRIEF-SYMLINK-SECRET\n").expect("write secret brief");
    std::fs::remove_file(&brief_path).expect("remove original brief");
    std::os::unix::fs::symlink(&secret_brief, &brief_path).expect("symlink brief");
    let drain_symlink_out = prompt_drain_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("drain with symlink brief");
    assert!(
        drain_symlink_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_symlink_out.stderr)
    );
    assert!(!prompt_drain_swarm.run.join("parts").exists());

    std::fs::remove_file(&brief_path).expect("remove brief symlink");
    std::fs::write(&brief_path, "unreadable brief\n").expect("write brief");
    std::fs::set_permissions(&brief_path, std::fs::Permissions::from_mode(0o000))
        .expect("chmod 000 brief");
    let drain_unreadable_out = prompt_drain_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("drain with unreadable brief");
    std::fs::set_permissions(&brief_path, std::fs::Permissions::from_mode(0o600))
        .expect("restore brief perms");
    assert!(
        drain_unreadable_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_unreadable_out.stderr)
    );
    assert!(!prompt_drain_swarm.run.join("parts").exists());

    let replace_zero = Swarm::new(&["exit 1"]);
    replace_zero.ended_failed("agents_ended");
    std::fs::create_dir_all(replace_zero.run.join("agents/0")).expect("create agents/0");
    let replace_zero_out = replace_zero
        .command("replace")
        .arg("0")
        .output()
        .expect("run replace 0");
    assert_eq!(replace_zero_out.status.code(), Some(1));
    let replace_zero_err = String::from_utf8_lossy(&replace_zero_out.stderr);
    assert!(
        replace_zero_err.contains("\"0\" is not an agent's number")
            && !replace_zero_err.contains("panicked"),
        "{replace_zero_err}"
    );
    assert!(replace_zero.run.join("agents/0").is_dir());
}

#[test]
fn usage_limit_single_provider_ends_run_immediately() {
    let swarm = Swarm::new(&[
        r#"await test -e $ROOT/two-started; echo "provider A exhausted" >&2; exit 3"#,
        r#"touch $ROOT/two-started; idle"#,
    ]);
    let brief = swarm.brief("brief.md", b"Work on the problem.\n");
    swarm.add_account("secret-single-acct", r#"{"api_key":"sk-single-a"}"#);
    let swarm = swarm.with("account", json!("secret-single-acct")).with(
        "agents",
        json!([
            { "name": "worker", "count": 2, "brief": brief },
        ]),
    );
    swarm.ended("usage_limit");
    assert!(
        swarm.events_named("agent_quiesced").is_empty(),
        "{:?}",
        swarm.events_named("agent_quiesced")
    );
    let end = swarm.end();
    assert_eq!(end["agent"], 1);
    assert_eq!(end["output_last_line"], "provider A exhausted");
    let status = swarm.status();
    assert!(
        status.starts_with("run\tended: usage_limit\t\"provider A exhausted\"\n"),
        "{status}"
    );
    assert!(!status.contains("\nquiesced\t"), "{status}");
    assert!(
        status.ends_with(
            "1\tworker\tmodel-under-test\tended: usage limit\t1\t$0.00\t0\t0\t-\t-\t\"provider A exhausted\"\n\
             2\tworker\tmodel-under-test\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{status}"
    );
    let journal = read(&swarm.run.join("journal.jsonl"));
    for secret in ["secret-single-acct", "auth.json"] {
        assert!(
            !journal.contains(secret),
            "journal leaked {secret}: {journal}"
        );
        assert!(!status.contains(secret), "status leaked {secret}: {status}");
    }
}

#[test]
fn usage_limit_quiesces_same_credential_cohort_keeps_other_provider_and_continues() {
    let swarm = Swarm::new(&[
        r#"
if grep -q "cohort-a-fresh" "$session/config.json"; then
    printf '3\n' > answer
    n=$(submit answer) || exit 2
    until results | grep -q "^$n	"; do sleep 0.02; done
    exit 0
fi
touch "$ROOT/a1-ready"
await test -e "$ROOT/all-ready"
echo "provider A quota exceeded" >&2
exit 3"#,
        r#"
if grep -q "cohort-a-fresh" "$session/config.json"; then
    exit 0
fi
echo $$ > "$ROOT/a2-pid"
touch "$ROOT/a2-ready"
idle"#,
        r#"
if grep -q "cohort-a-fresh" "$session/config.json"; then
    exit 0
fi
touch "$ROOT/a3-ready"
exit 1"#,
        r#"
if test -e "$ROOT/part2"; then
    exit 0
fi
touch "$ROOT/b4-ready"
await test -e "$ROOT/release-4"
printf '7\n' > answer
n=$(submit answer) || exit 2
until results | grep -q "^$n	"; do sleep 0.02; done
exit 0"#,
    ])
    .allow_restarts()
    .with_continue_wait(Some(30));
    let brief_a = swarm.brief("brief-a.md", b"Provider A worker.\n");
    let brief_b = swarm.brief("brief-b.md", b"Provider B worker.\n");
    swarm.add_account("cohort-a", r#"{"api_key":"sk-cohort-a"}"#);
    swarm.add_account("cohort-b", r#"{"api_key":"sk-cohort-b"}"#);
    swarm.add_account("cohort-a-fresh", r#"{"api_key":"sk-cohort-a-fresh"}"#);

    let swarm = swarm
        .with("minutes", json!(1.0))
        .with("account", json!("cohort-a"))
        .with(
            "agents",
            json!([
                { "name": "prov-a", "count": 2, "brief": brief_a },
                { "name": "prov-a-alias", "count": 1, "brief": brief_a, "account": "cohort-a" },
                {
                    "name": "prov-b",
                    "count": 1,
                    "brief": brief_b,
                    "provider": "anthropic",
                    "model": "claude-under-test",
                    "api_base": "https://anthropic.invalid",
                    "account": "cohort-b",
                    "max_output_tokens": 1024,
                },
            ]),
        );

    let child = swarm.spawn();
    wait_for("all agents ready and agent 3 waiting restart", || {
        swarm.root.join("a1-ready").exists()
            && swarm.root.join("a2-ready").exists()
            && swarm.root.join("a3-ready").exists()
            && swarm.root.join("b4-ready").exists()
            && swarm
                .events_named("agent_exit")
                .iter()
                .any(|event| event["agent"] == 3 && event["then"] == "restart")
    });
    std::fs::write(swarm.root.join("all-ready"), "").expect("release trigger");

    wait_for("credential A cohort quiesced", || {
        swarm.events_named("agent_quiesced").len() == 3
    });

    let quiesced = swarm.events_named("agent_quiesced");
    let mut quiesced_agents: Vec<u64> = quiesced
        .iter()
        .map(|event| event["agent"].as_u64().expect("agent number"))
        .collect();
    quiesced_agents.sort_unstable();
    assert_eq!(quiesced_agents, vec![1, 2, 3], "{quiesced:?}");
    for event in &quiesced {
        assert_eq!(event["reason"], "usage_limit", "{event}");
        assert_eq!(event["triggered_by"], 1, "{event}");
    }

    let a2_pid = read(&swarm.root.join("a2-pid")).trim().to_owned();
    let kill_check = Command::new("kill")
        .args(["-0", &a2_pid])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("probe agent 2 pid");
    assert!(
        !kill_check.success(),
        "quiesced sibling agent 2 pid {a2_pid} is still alive"
    );

    assert!(
        swarm
            .events_named("agent_exit")
            .iter()
            .all(|event| event["agent"] != 2),
        "quiesced sibling must not emit agent_exit: {:?}",
        swarm.events_named("agent_exit")
    );
    assert_eq!(
        swarm
            .events_named("agent_start")
            .iter()
            .filter(|event| event["agent"] == 3)
            .count(),
        1,
        "quiesced waiting-restart sibling must not restart"
    );

    let live_status = swarm.status();
    assert!(live_status.starts_with("run\trunning\n"), "{live_status}");
    assert!(
        live_status.contains("\nquiesced\t3 (usage_limit: agents 1, 2, 3)\n"),
        "{live_status}"
    );
    assert!(
        live_status.contains(
            "1\tprov-a\tmodel-under-test\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t\"provider A quota exceeded\"\n\
             2\tprov-a\tmodel-under-test\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t-\n\
             3\tprov-a-alias\tmodel-under-test\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{live_status}"
    );
    assert!(
        live_status.contains("\n4\tprov-b\tclaude-under-test\trunning\t1\t"),
        "{live_status}"
    );

    std::fs::write(swarm.root.join("release-4"), "").expect("release agent 4");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: agents_finished\n"
    );
    assert_eq!(swarm.end()["reason"], "agents_finished");
    assert_eq!(swarm.result("4", 1)["verdict"], "valid");
    assert_eq!(swarm.result("4", 1)["measure"], 7.0);

    let final_status = swarm.status();
    assert!(
        final_status.starts_with("run\tended: agents_finished\n"),
        "{final_status}"
    );
    assert!(
        final_status.contains("\nquiesced\t3 (usage_limit: agents 1, 2, 3)\n"),
        "{final_status}"
    );
    assert!(
        final_status.ends_with(
            "1\tprov-a\tmodel-under-test\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t\"provider A quota exceeded\"\n\
             2\tprov-a\tmodel-under-test\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t-\n\
             3\tprov-a-alias\tmodel-under-test\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t-\n\
             4\tprov-b\tclaude-under-test\tfinished\t1\t$0.00\t1\t1\t7\t-\t-\n"
        ),
        "{final_status}"
    );

    let journal = read(&swarm.run.join("journal.jsonl"));
    for secret in ["cohort-a", "cohort-b", "auth.json"] {
        assert!(
            !journal.contains(secret),
            "journal leaked {secret}: {journal}"
        );
        assert!(
            !live_status.contains(secret),
            "live status leaked {secret}: {live_status}"
        );
        assert!(
            !final_status.contains(secret),
            "final status leaked {secret}: {final_status}"
        );
    }

    std::fs::write(swarm.root.join("part2"), "").expect("mark part2");
    let swarm = swarm.with("account", json!("cohort-a-fresh")).with(
        "agents",
        json!([
            { "name": "prov-a", "count": 2, "brief": brief_a },
            { "name": "prov-a-alias", "count": 1, "brief": brief_a, "account": "cohort-a-fresh" },
            {
                "name": "prov-b",
                "count": 1,
                "brief": brief_b,
                "provider": "anthropic",
                "model": "claude-under-test",
                "api_base": "https://anthropic.invalid",
                "account": "cohort-b",
                "max_output_tokens": 1024,
            },
        ]),
    );
    swarm.continued("agents_finished");
    assert_eq!(swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["measure"], 3.0);
    let continued_status = swarm.status();
    assert!(
        continued_status.starts_with("run\tended: agents_finished\n"),
        "{continued_status}"
    );
    assert!(
        !continued_status.contains("\nquiesced\t"),
        "part 2 must clear prior part's quiesced summary: {continued_status}"
    );
    assert!(
        continued_status.ends_with(
            "1\tprov-a\tmodel-under-test\tfinished\t2\t$0.00\t1\t1\t3\t-\t-\n\
             2\tprov-a\tmodel-under-test\tfinished\t2\t$0.00\t0\t0\t-\t-\t-\n\
             3\tprov-a-alias\tmodel-under-test\tfinished\t2\t$0.00\t0\t0\t-\t-\t-\n\
             4\tprov-b\tclaude-under-test\tfinished\t2\t$0.00\t1\t1\t7\t-\t-\n"
        ),
        "{continued_status}"
    );
}

#[test]
fn usage_limit_second_provider_exhausted_ends_run_cleanly() {
    let swarm = Swarm::new(&[
        r#"
await test -e "$ROOT/ready-all"
echo "quota A exhausted" >&2
exit 3"#,
        r#"
touch "$ROOT/a2-done-turn"
exit 0"#,
        r#"
touch "$ROOT/b3-ready"
await test -e "$ROOT/release-3"
echo "quota B exhausted" >&2
exit 3"#,
    ])
    .with_continue_wait(Some(30));
    let brief = swarm.brief("brief.md", b"Work.\n");
    swarm.add_account("second-a", r#"{"api_key":"sk-second-a"}"#);
    swarm.add_account("second-b", r#"{"api_key":"sk-second-b"}"#);

    let swarm = swarm
        .with("minutes", json!(5.0))
        .with("account", json!("second-a"))
        .with(
            "agents",
            json!([
                { "name": "acct-a", "count": 2, "brief": brief },
                { "name": "acct-b", "count": 1, "brief": brief, "account": "second-b" },
            ]),
        );

    let child = swarm.spawn();
    wait_for("agent 2 waiting continue and agent 3 running", || {
        swarm.root.join("a2-done-turn").exists()
            && swarm.root.join("b3-ready").exists()
            && swarm
                .events_named("agent_exit")
                .iter()
                .any(|event| event["agent"] == 2 && event["then"] == "continue")
    });
    std::fs::write(swarm.root.join("ready-all"), "").expect("trigger provider A limit");

    wait_for("provider A agents quiesced", || {
        swarm.events_named("agent_quiesced").len() == 2
    });
    let live_status = swarm.status();
    assert!(live_status.starts_with("run\trunning\n"), "{live_status}");
    assert!(
        live_status.contains("\nquiesced\t2 (usage_limit: agents 1, 2)\n"),
        "{live_status}"
    );
    assert!(
        live_status.contains("\n3\tacct-b\tmodel-under-test\trunning\t1\t"),
        "{live_status}"
    );

    std::fs::write(swarm.root.join("release-3"), "").expect("trigger provider B limit");
    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: usage_limit\n"
    );
    let end = swarm.end();
    assert_eq!(end["reason"], "usage_limit");
    assert_eq!(end["agent"], 3);
    assert_eq!(end["output_last_line"], "quota B exhausted");
    let final_status = swarm.status();
    assert!(
        final_status.starts_with("run\tended: usage_limit\t\"quota B exhausted\"\n"),
        "{final_status}"
    );
    assert!(
        final_status.contains("\nquiesced\t2 (usage_limit: agents 1, 2)\n"),
        "{final_status}"
    );
    assert!(
        final_status.ends_with(
            "1\tacct-a\tmodel-under-test\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t\"quota A exhausted\"\n\
             2\tacct-a\tmodel-under-test\tquiesced (usage_limit)\t1\t$0.00\t0\t0\t-\t-\t-\n\
             3\tacct-b\tmodel-under-test\tended: usage limit\t1\t$0.00\t0\t0\t-\t-\t\"quota B exhausted\"\n"
        ),
        "{final_status}"
    );
    let journal = read(&swarm.run.join("journal.jsonl"));
    for secret in ["second-a", "second-b"] {
        assert!(
            !journal.contains(secret),
            "journal leaked {secret}: {journal}"
        );
        assert!(
            !final_status.contains(secret),
            "status leaked {secret}: {final_status}"
        );
    }
}

#[test]
fn usage_limit_multi_credential_bwrap_and_malformed_quiesced_event_rejected() {
    let swarm = Swarm::new(&[
        r#"
touch ready
until [ -e all-started ]; do sleep 0.02; done
echo "native pool exhausted" >&2
exit 3"#,
        r#"
touch ready
idle"#,
        r#"
touch ready
until [ -e release-3 ]; do sleep 0.02; done
printf '9\n' > answer
n=$(submit answer) || exit 2
until results | grep -q "^$n	"; do sleep 0.02; done
exit 0"#,
    ]);
    let brief_native = swarm.brief("brief-native.md", b"Native worker.\n");
    let brief_solo = swarm.brief("brief-solo.md", b"Solo worker.\n");
    swarm.add_account("mixed-cred", r#"{"api_key":"sk-multi-a"}"#);
    swarm.add_account("solo-cred", r#"{"api_key":"sk-multi-b"}"#);

    let swarm = swarm
        .with("sandbox", json!("bwrap"))
        .with("minutes", json!(1.0))
        .with("account", json!("mixed-cred"))
        .with(
            "agents",
            json!([
                { "name": "native-pool", "count": 2, "brief": brief_native },
                {
                    "name": "native-solo",
                    "count": 1,
                    "brief": brief_solo,
                    "account": "solo-cred",
                },
            ]),
        );

    let child = swarm.spawn();
    wait_for("agents 1, 2 and 3 ready under bwrap", || {
        swarm.work(1, "ready").exists()
            && swarm.work(2, "ready").exists()
            && swarm.work(3, "ready").exists()
    });
    std::fs::write(swarm.work(1, "all-started"), "").expect("trigger native limit");

    wait_for("cohort quiesced while solo 3 runs", || {
        swarm.events_named("agent_quiesced").len() == 2
    });
    let live_status = swarm.status();
    assert!(live_status.starts_with("run\trunning\n"), "{live_status}");
    assert!(
        live_status.contains("\nquiesced\t2 (usage_limit: agents 1, 2)\n"),
        "{live_status}"
    );
    assert!(
        live_status.contains("\n3\tnative-solo\tmodel-under-test\trunning\t1\t"),
        "{live_status}"
    );

    std::fs::write(swarm.work(3, "release-3"), "").expect("release solo 3");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "smenos: the run ended: agents_finished\n"
    );
    assert_eq!(swarm.result("3", 1)["verdict"], "valid");
    assert_eq!(swarm.result("3", 1)["measure"], 9.0);

    let journal = read(&swarm.run.join("journal.jsonl"));
    let final_status = swarm.status();
    for secret in ["mixed-cred", "solo-cred", "auth.json"] {
        assert!(
            !journal.contains(secret),
            "journal leaked {secret}: {journal}"
        );
        assert!(
            !live_status.contains(secret),
            "live status leaked {secret}: {live_status}"
        );
        assert!(
            !final_status.contains(secret),
            "final status leaked {secret}: {final_status}"
        );
    }

    let original_journal = read(&swarm.run.join("journal.jsonl"));
    for (bad_line, expected_fragment) in [
        (
            json!({"event": "agent_quiesced", "at": 9999, "reason": "usage_limit"}).to_string(),
            "missing field `agent`",
        ),
        (
            json!({"event": "agent_quiesced", "at": 9999, "agent": 0, "reason": "usage_limit"})
                .to_string(),
            "agent 0",
        ),
        (
            json!({"event": "agent_quiesced", "at": 9999, "agent": 1}).to_string(),
            "missing field `reason`",
        ),
    ] {
        std::fs::write(
            swarm.run.join("journal.jsonl"),
            format!("{original_journal}{bad_line}\n"),
        )
        .expect("write malformed journal");
        let bad_out = swarm.command("status").output().expect("run status");
        assert_eq!(bad_out.status.code(), Some(1), "{bad_line}");
        let err = String::from_utf8_lossy(&bad_out.stderr);
        assert!(
            err.contains(expected_fragment) && !err.contains("panicked"),
            "{bad_line}: {err}"
        );
    }
    std::fs::write(swarm.run.join("journal.jsonl"), original_journal).expect("restore journal");
}
