use super::*;

#[test]
fn role_overrides_validation_refuses_invalid_values() {
    let base = Swarm::new(&["exit 1"]);
    let brief = base.brief("role.md", b"Focus on proofs.\n");
    for (key, value, expected) in [
        ("model", json!(""), "model is blank"),
        ("model", json!("   \t "), "model is blank"),
        ("reasoning_effort", json!(""), "reasoning_effort is blank"),
        (
            "reasoning_effort",
            json!(" \n "),
            "reasoning_effort is blank",
        ),
        (
            "agents",
            json!([{ "name": "scout", "brief": brief, "model": "" }]),
            "the model of agent \"scout\" is blank",
        ),
        (
            "agents",
            json!([{ "name": "scout", "brief": brief, "model": "  " }]),
            "the model of agent \"scout\" is blank",
        ),
        (
            "agents",
            json!([{ "name": "scout", "brief": brief, "reasoning_effort": "" }]),
            "the reasoning_effort of agent \"scout\" is blank",
        ),
        (
            "agents",
            json!([{ "name": "scout", "brief": brief, "reasoning_effort": "\t" }]),
            "the reasoning_effort of agent \"scout\" is blank",
        ),
        (
            "agents",
            json!([{
                "name": "scout",
                "brief": brief,
                "prices": { "input": -1.0, "cached_input": 0.5, "output": 2.0 },
            }]),
            "prices.input of agent \"scout\" is -1; give dollars per million tokens, zero or more",
        ),
        (
            "agents",
            json!([{
                "name": "scout",
                "brief": brief,
                "prices": { "input": 1.0, "cached_input": -0.25, "output": 2.0 },
            }]),
            "prices.cached_input of agent \"scout\" is -0.25; give dollars per million tokens, zero or more",
        ),
        (
            "agents",
            json!([{
                "name": "scout",
                "brief": brief,
                "prices": { "input": 1.0, "cached_input": 0.5, "output": -3.0 },
            }]),
            "prices.output of agent \"scout\" is -3; give dollars per million tokens, zero or more",
        ),
        (
            "agents",
            json!([{
                "name": "scout",
                "brief": brief,
                "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0, "extra": 0.0 },
            }]),
            "unknown field `extra`",
        ),
        (
            "agents",
            json!([{
                "name": "scout",
                "brief": brief,
                "mount_results": false,
            }]),
            "unknown field `mount_results`",
        ),
        (
            "agents",
            json!([{
                "name": "scout",
                "brief": brief,
                "mount_results": true,
            }]),
            "unknown field `mount_results`",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).with(key, value);
        let error = swarm.refused();
        assert!(error.contains(expected), "{key}: {error}");
        assert!(!swarm.run.join("journal.jsonl").exists());
    }

    let ok_swarm = Swarm::new(&["exit 1"]);
    let ok_brief = ok_swarm.brief("ok.md", b"Valid role brief.\n");
    let ok_swarm = ok_swarm.with(
        "agents",
        json!([{
            "name": "scout",
            "brief": ok_brief,
        }]),
    );
    ok_swarm.ended_failed("agents_ended");
}

#[test]
fn role_overrides_model_reasoning_effort_and_prices_propagate_to_agents_budget_and_status() {
    let agent_one = format!(
        r#"
cp "$session/config.json" seen_config.json
if [ -e "$ROOT/hold_one" ]; then
    await test -e "$ROOT/agent2_part2_seen"
    {MODEL_CALL}
    idle
fi
{MODEL_CALL}
exit 1"#
    );
    let agent_other = format!(
        r#"
echo start >> starts
cp "$session/config.json" seen_config.json
if [ "$(wc -l < starts)" -eq 1 ]; then
    {MODEL_CALL}
else
    touch "$ROOT/agent${{SMENOS_AGENT}}_part2_seen"
fi
exit 1"#
    );
    let swarm = Swarm::new(&[&agent_one, &agent_other, &agent_other, &agent_other]);
    let explorer = swarm.brief("explorer.md", b"Explore fast.\n");
    let builder = swarm.brief("builder.md", b"Build carefully.\n");
    let verifier = swarm.brief("verifier.md", b"Verify thoroughly.\n");
    let explorer_local = swarm.brief("explorer-local.md", b"Explore locally.\n");
    let swarm = swarm.with("budget_dollars", json!(5.0)).with(
        "agents",
        json!([
            {
                "name": "explorer",
                "brief": explorer,
                "model": "model-explorer",
                "reasoning_effort": "low",
                "prices": { "input": 2.0, "cached_input": 1.0, "output": 4.0 },
            },
            {
                "name": "builder",
                "brief": builder,
                "model": "model-builder",
            },
            {
                "name": "verifier",
                "brief": verifier,
            },
            {
                "name": "explorer",
                "brief": explorer_local,
                "model": "model-local",
                "reasoning_effort": "none",
                "prices": { "input": 0.0, "cached_input": 0.0, "output": 0.0 },
            },
        ]),
    );
    swarm.ended("agents_ended");
    assert_eq!(swarm.end()["spend_dollars"], 2.0);

    for (agent, expected_model, expected_effort) in [
        (1, "model-explorer", "low"),
        (2, "model-builder", "high"),
        (3, "model-under-test", "high"),
        (4, "model-local", "none"),
    ] {
        let cfg: Value =
            serde_json::from_str(&read(&swarm.work(agent, "seen_config.json"))).expect("config");
        assert_eq!(
            cfg,
            json!({
                "model": expected_model,
                "reasoning_effort": expected_effort,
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

    let status = swarm.status();
    assert!(status.contains("\nspend\t$2.00 / $5.00\n"), "{status}");
    assert!(
        status.ends_with(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\texplorer\tmodel-explorer\tended: exit 1 after 0 restarts\t1\t$1.00\t0\t0\t-\t-\tnone\n\
             2\tbuilder\tmodel-builder\tended: exit 1 after 0 restarts\t1\t$0.50\t0\t0\t-\t-\tnone\n\
             3\tverifier\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.50\t0\t0\t-\t-\tnone\n\
             4\texplorer\tmodel-local\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    swarm.replace(1);
    let status_after_replace = swarm.status();
    assert!(
        status_after_replace.contains("\nspend\t$2.00 / $5.00\n"),
        "{status_after_replace}"
    );
    assert!(
        status_after_replace
            .contains("\n1\texplorer\tmodel-explorer\tended: exit 1 after 0 restarts\t1\t$1.00\t"),
        "{status_after_replace}"
    );

    std::fs::write(swarm.root.join("hold_one"), "").expect("hold agent 1");
    let swarm = swarm.with("budget_dollars", json!(3.0)).with(
        "agents",
        json!([
            {
                "name": "explorer",
                "brief": explorer,
                "model": "model-explorer-v2",
                "reasoning_effort": "medium",
                "prices": { "input": 2.0, "cached_input": 1.0, "output": 4.0 },
            },
            {
                "name": "builder",
                "brief": builder,
                "model": "model-builder",
                "reasoning_effort": "minimal",
            },
            {
                "name": "verifier",
                "brief": verifier,
            },
            {
                "name": "explorer",
                "brief": explorer_local,
                "model": "model-local",
                "reasoning_effort": "none",
                "prices": { "input": 0.0, "cached_input": 0.0, "output": 0.0 },
            },
        ]),
    );
    swarm.continued("budget");
    assert_eq!(swarm.last_end()["spend_dollars"], 3.0);

    let cfg1: Value =
        serde_json::from_str(&read(&swarm.work(1, "seen_config.json"))).expect("config 1");
    assert_eq!(cfg1["model"], "model-explorer-v2");
    assert_eq!(cfg1["reasoning_effort"], "medium");
    let cfg2: Value =
        serde_json::from_str(&read(&swarm.work(2, "seen_config.json"))).expect("config 2");
    assert_eq!(cfg2["model"], "model-builder");
    assert_eq!(cfg2["reasoning_effort"], "minimal");

    let final_status = swarm.status();
    assert!(
        final_status.contains("\nspend\t$3.00 / $3.00\n"),
        "{final_status}"
    );
    assert!(
        final_status.contains("\n1\texplorer\tmodel-explorer-v2\tstopped\t2\t$2.00\t"),
        "{final_status}"
    );
    assert!(
        final_status
            .lines()
            .any(|line| line.starts_with("2\tbuilder\t") && line.contains("\t$0.50\t0\t0\t-\t")),
        "{final_status}"
    );
    assert!(
        final_status
            .lines()
            .any(|line| line.starts_with("3\tverifier\t") && line.contains("\t$0.50\t0\t0\t-\t")),
        "{final_status}"
    );
    assert!(
        final_status
            .lines()
            .any(|line| line.starts_with("4\texplorer\t") && line.contains("\t$0.00\t0\t0\t-\t")),
        "{final_status}"
    );
}

#[test]
fn role_mount_results_false_under_bwrap_hides_payloads_while_keeping_metadata_live() {
    let frontier_swarm = Swarm::new(&[
        r#"
cat "$SMENOS_RUN/frontier/0/answer" > pkg_payload
printf '{"valid":true,"metrics":{"gap":1.5,"work":20.0},"notes":"builder hit"}\n' > answer
n=$(submit answer)
await judged "$n"
cat "$SMENOS_RUN/frontier/1/answer" > own_payload
results > list_a1
exit 1"#,
        r#"
has_two() { grep -q '"id": 1' "$SMENOS_RUN/frontier/frontier.json" 2>/dev/null; }
await has_two
cp "$SMENOS_RUN/frontier/frontier.json" seen_frontier.json
ls "$SMENOS_RUN" | sort > seen_root
results > list_out
for path in \
    "$SMENOS_RUN/config.json" \
    "$SMENOS_RUN/results" \
    "$SMENOS_RUN/results/package/0/answer" \
    "$SMENOS_RUN/results/1/1/answer" \
    "$SMENOS_RUN/results-meta" \
    "$SMENOS_RUN/shared"; do
    if [ -e "$path" ]; then
        echo "EXISTS:$path" >> leaks
    fi
done
if cat "$SMENOS_RUN/results/package/0/answer" 2> pkg_err; then
    echo "READ_PKG" >> leaks
fi
if cat "$SMENOS_RUN/results/1/1/answer" 2> a1_err; then
    echo "READ_A1" >> leaks
fi
if (echo forged > "$SMENOS_RUN/frontier/frontier.json") 2>/dev/null; then
    echo "WROTE_BATON" >> leaks
fi
exit 1"#,
    ])
    .judge_metrics(json!({ "gap": "lower", "work": "lower" }))
    .starting_record(
        "{\"valid\":true,\"metrics\":{\"gap\":5.0,\"work\":10.0},\"notes\":\"seed\"}\n",
    )
    .with("sandbox", json!("bwrap"));
    let builder_brief = frontier_swarm.brief("builder.md", b"Build solutions.\n");
    let bib_brief = frontier_swarm.brief("bib.md", b"Survey literature without raw results.\n");
    let frontier_swarm = frontier_swarm.with(
        "agents",
        json!([
            { "name": "builder", "brief": builder_brief },
            { "name": "bibliographer", "brief": bib_brief },
        ]),
    );
    frontier_swarm.ended("agents_ended");

    assert!(
        read(&frontier_swarm.work(1, "pkg_payload")).contains("\"gap\":5.0"),
        "{}",
        read(&frontier_swarm.work(1, "pkg_payload"))
    );
    assert!(
        read(&frontier_swarm.work(1, "own_payload")).contains("builder hit"),
        "{}",
        read(&frontier_swarm.work(1, "own_payload"))
    );
    assert!(
        !frontier_swarm.work(2, "leaks").exists(),
        "unexpected leak: {}",
        read(&frontier_swarm.work(2, "leaks"))
    );
    assert!(
        read(&frontier_swarm.work(2, "pkg_err")).contains("No such file or directory"),
        "{}",
        read(&frontier_swarm.work(2, "pkg_err"))
    );
    assert!(
        read(&frontier_swarm.work(2, "a1_err")).contains("No such file or directory"),
        "{}",
        read(&frontier_swarm.work(2, "a1_err"))
    );
    assert_eq!(
        read(&frontier_swarm.work(2, "seen_root")),
        "agents\nbin\nfrontier\nsubmit\n"
    );
    let seen_frontier_raw = read(&frontier_swarm.work(2, "seen_frontier.json"));
    assert!(
        !seen_frontier_raw.contains("notes") && !seen_frontier_raw.contains("builder hit"),
        "{seen_frontier_raw}"
    );
    let seen_frontier: Value = serde_json::from_str(&seen_frontier_raw).expect("frontier.json");
    assert_eq!(
        seen_frontier,
        json!([
            { "id": 0, "metrics": { "gap": 5.0, "work": 10.0 } },
            { "id": 1, "metrics": { "gap": 1.5, "work": 20.0 } },
        ])
    );
    assert_eq!(
        read(&frontier_swarm.work(1, "list_a1")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n\
         1\tvalid\tgap=1.5 work=20\tfrontier\t\"builder hit\"\n"
    );
    assert_eq!(
        read(&frontier_swarm.work(2, "list_out")),
        "number\tverdict\tmetrics\tfrontier\tnotes\n"
    );

    let task1 = read(&frontier_swarm.run.join("agents/1/task.md"));
    assert!(
        task1.contains("The current non-dominated frontier metadata (frontier.json) and entry directories (<id>/) are read-only in"),
        "{task1}"
    );
    assert!(
        !task1.contains("The judged submissions and their files are in"),
        "{task1}"
    );
    let task2 = read(&frontier_swarm.run.join("agents/2/task.md"));
    assert!(
        task2.contains("The current non-dominated frontier metadata (frontier.json) and entry directories (<id>/) are read-only in"),
        "{task2}"
    );

    let folder_swarm = Swarm::new(&[
        r#"
cat "$SMENOS_RUN/record/answer" > pkg
echo 3 > answer
n=$(submit answer)
await judged "$n"
cat "$SMENOS_RUN/record/answer" > rec
touch a1_done
exit 1"#,
        r#"
rec_updated() { grep -qx 3 "$SMENOS_RUN/record/answer" 2>/dev/null; }
await rec_updated
cp "$SMENOS_RUN/record/record.json" seen_rec.json
ls "$SMENOS_RUN" | sort > seen_root
results > listing
for path in \
    "$SMENOS_RUN/config.json" \
    "$SMENOS_RUN/results" \
    "$SMENOS_RUN/results/package/0/answer" \
    "$SMENOS_RUN/results/1/1/answer" \
    "$SMENOS_RUN/results-meta" \
    "$SMENOS_RUN/shared"; do
    if [ -e "$path" ]; then
        echo "EXISTS:$path" >> leaks
    fi
done
exit 1"#,
    ])
    .starting_record("9\n")
    .with("sandbox", json!("bwrap"));
    let fb1 = folder_swarm.brief("b.md", b"Build.\n");
    let fb2 = folder_swarm.brief("a.md", b"Analyze.\n");
    let folder_swarm = folder_swarm.with(
        "agents",
        json!([
            { "name": "builder", "brief": fb1 },
            { "name": "analyst", "brief": fb2 },
        ]),
    );
    folder_swarm.ended("agents_ended");

    assert_eq!(read(&folder_swarm.work(1, "rec")), "3\n");
    assert_eq!(read(&folder_swarm.work(1, "pkg")), "9\n");
    assert!(
        !folder_swarm.work(2, "leaks").exists(),
        "{}",
        read(&folder_swarm.work(2, "leaks"))
    );
    assert_eq!(
        read(&folder_swarm.work(2, "seen_root")),
        "agents\nbin\nrecord\nsubmit\n"
    );
    let seen_rec: Value =
        serde_json::from_str(&read(&folder_swarm.work(2, "seen_rec.json"))).expect("record.json");
    assert_eq!(seen_rec, json!({ "id": 1, "measure": 3.0 }));
    assert_eq!(
        read(&folder_swarm.work(2, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n"
    );

    let none_swarm = Swarm::new(&[
        r#"
echo 5 > answer
n=$(submit answer)
await judged "$n"
exit 1"#,
        r#"
echo 4 > answer
n=$(submit answer)
await judged "$n"
ls "$SMENOS_RUN" | sort > seen_root
results > listing
for path in \
    "$SMENOS_RUN/record" \
    "$SMENOS_RUN/results" \
    "$SMENOS_RUN/results-meta" \
    "$SMENOS_RUN/config.json"; do
    if [ -e "$path" ]; then
        echo "EXISTS:$path" >> leaks
    fi
done
exit 1"#,
    ])
    .starting_record("9\n")
    .with("isolated", json!(true))
    .with("sandbox", json!("bwrap"));
    let nb1 = none_swarm.brief("nb1.md", b"Worker 1.\n");
    let nb2 = none_swarm.brief("nb2.md", b"Worker 2.\n");
    let none_swarm = none_swarm.with(
        "agents",
        json!([
            { "name": "worker", "brief": nb1 },
            { "name": "blind", "brief": nb2 },
        ]),
    );
    none_swarm.ended("agents_ended");

    assert!(
        !none_swarm.work(2, "leaks").exists(),
        "{}",
        read(&none_swarm.work(2, "leaks"))
    );
    assert_eq!(
        read(&none_swarm.work(2, "seen_root")),
        "agents\nbin\nsubmit\n"
    );
    assert_eq!(
        read(&none_swarm.work(2, "listing")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         1\tvalid\t4\trecord\t\"ok\"\n"
    );
}

#[test]
fn existing_roles_continue_and_sync_results_meta_cleanly() {
    let swarm = Swarm::new(&[
        r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    echo 5 > answer
    submit answer > /dev/null
    await judged 1
    exit 1
    ;;
2)
    exit 1
    ;;
3)
    echo "withdraw 4 [1]" > answer
    submit answer > /dev/null
    await judged 2
    results > listing_a1_part3
    exit 1
    ;;
esac"#,
        r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    exit 1
    ;;
2)
    results > listing_part2
    cat "$SMENOS_RUN/record/answer" > payload_part2
    cp "$SMENOS_RUN/record/record.json" meta_part2.json
    exit 1
    ;;
3)
    cat "$session"/inbox/*-continues.md > continues_part3
    cp "$session/config.json" config_part3.json
    rec_updated() { grep -q '"id": 2' "$SMENOS_RUN/record/record.json" 2>/dev/null; }
    await rec_updated
    cp "$SMENOS_RUN/record/record.json" meta_part3.json
    for path in \
        "$SMENOS_RUN/results" \
        "$SMENOS_RUN/results-meta" \
        "$SMENOS_RUN/config.json" \
        "$SMENOS_RUN/shared"; do
        if [ -e "$path" ]; then
            echo "EXISTS:$path" >> leaks_part3
        fi
    done
    exit 1
    ;;
esac"#,
    ])
    .starting_record("9\n")
    .with("sandbox", json!("bwrap"));
    let builder = swarm.brief("builder.md", b"Build.\n");
    let analyst = swarm.brief("analyst.md", b"Analyze.\n");
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "builder", "brief": builder },
            { "name": "analyst", "brief": analyst.clone() },
        ]),
    );
    swarm.ended("agents_ended");
    assert_eq!(
        swarm.events_named("start")[0]["names"],
        json!(["builder", "analyst"])
    );
    assert!(!swarm.run.join("results-meta").exists());

    let _ = std::fs::remove_dir_all(swarm.run.join("record"));
    swarm.continued("agents_ended");
    assert_eq!(read(&swarm.work(2, "payload_part2")), "5\n");
    let meta_part2: Value =
        serde_json::from_str(&read(&swarm.work(2, "meta_part2.json"))).expect("meta part2");
    assert_eq!(meta_part2, json!({ "id": 1, "measure": 5.0 }));
    assert_eq!(
        read(&swarm.work(2, "listing_part2")),
        "number\tverdict\tmeasure\trecord\tnotes\n"
    );

    std::fs::write(&analyst, "Analyze updated.\n").expect("update analyst brief");
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "builder", "brief": builder },
            {
                "name": "analyst",
                "brief": analyst,
                "model": "model-analyst",
                "reasoning_effort": "low",
            },
        ]),
    );
    swarm.continued("agents_ended");

    assert!(
        !swarm.work(2, "leaks_part3").exists(),
        "{}",
        read(&swarm.work(2, "leaks_part3"))
    );
    let cfg: Value =
        serde_json::from_str(&read(&swarm.work(2, "config_part3.json"))).expect("config part3");
    assert_eq!(cfg["model"], "model-analyst");
    assert_eq!(cfg["reasoning_effort"], "low");
    assert!(
        read(&swarm.work(2, "continues_part3")).contains("task.md changed"),
        "{}",
        read(&swarm.work(2, "continues_part3"))
    );
    let meta_part3: Value =
        serde_json::from_str(&read(&swarm.work(2, "meta_part3.json"))).expect("meta part3");
    assert_eq!(meta_part3, json!({ "id": 2, "measure": 4.0 }));
    assert_eq!(
        read(&swarm.work(1, "listing_a1_part3")),
        "number\tverdict\tmeasure\trecord\tnotes\n\
         2\tvalid\t4\trecord\t\"ok\"\n\
         1\twithdrawn\t5\t-\t\"ok\"\n"
    );
}

#[test]
fn swarm_status_last_move_tracks_active_time_and_excludes_crash_gap_and_agent_replaced() {
    let frontier_run = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1)
    exit 1
    ;;
2)
    printf '%s\n' '{"valid":true,"metrics":{"work":50,"gap":5},"notes":"first"}' > answer
    submit answer > /dev/null
    await judged 1
    exit 1
    ;;
3)
    printf '%s\n' '{"valid":true,"metrics":{"work":40,"gap":6},"notes":"second"}' > answer
    submit answer > /dev/null
    await judged 2
    exit 1
    ;;
esac"#])
    .judge_metrics(json!({ "work": "lower", "gap": "higher" }));

    frontier_run.ended_failed("agents_ended");
    let nl_status_1 = frontier_run.status();
    assert!(
        nl_status_1.contains("\nfrontier\tnone\nlast_move\tnone\n"),
        "{nl_status_1}"
    );

    frontier_run.continued("agents_ended");
    let mut nl_lines = Vec::new();
    let mut start_seen = 0_u64;
    for mut event in frontier_run.events() {
        let name = event["event"].as_str().expect("event name").to_owned();
        if name == "start" {
            start_seen += 1;
        }
        let ts = match (start_seen, name.as_str()) {
            (1, "start") => 1_000_u64,
            (1, "end") => 1_300_u64,
            (1, _) => 1_100_u64,
            (2, "start") => 10_000_u64,
            (2, "frontier") => 10_120_u64,
            (2, "end") => 10_600_u64,
            (2, _) => 10_120_u64,
            _ => 10_600_u64,
        };
        event["at"] = json!(ts);
        nl_lines.push(event.to_string());
    }
    std::fs::write(
        frontier_run.run.join("journal.jsonl"),
        format!("{}\n", nl_lines.join("\n")),
    )
    .expect("rewrite frontier journal");

    let nl_status_2 = frontier_run.status();
    assert!(
        nl_status_2.contains("\nlast_move\t8m ago\n"),
        "active age after frontier move at 10120 until end at 10600 is 8m: {nl_status_2}"
    );

    frontier_run.continued("agents_ended");
    let nl_status_3 = frontier_run.status();
    assert!(
        nl_status_3.contains("\nlast_move\t0m ago\n"),
        "new frontier movement in part 3 resets last_move to 0m ago: {nl_status_3}"
    );

    let swarm = Swarm::new(&["exit 1"]).starting_record("10\n");

    swarm.ended_failed("agents_ended");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs();
    let part1_start = now - 7_200;
    let part1_record = part1_start + 60;
    let part1_last_active = part1_start + 120;
    let offline_replace = part1_start + 3_600;

    let mut crashed_journal = Vec::new();
    for mut event in swarm.events() {
        let name = event["event"].as_str().expect("event name").to_owned();
        if name == "end" {
            continue;
        }
        let ts = match name.as_str() {
            "start" => part1_start,
            "result" | "record" => part1_record,
            _ => part1_last_active,
        };
        event["at"] = json!(ts);
        crashed_journal.push(event.to_string());
    }
    crashed_journal.push(format!(
        r#"{{"event":"agent_replaced","at":{offline_replace},"agent":1,"leg":2,"name":null,"model":"model-under-test","prices":{{"input":1.0,"cached_input":0.5,"output":2.0}},"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"dollars":0.0,"trace_offset":0}}"#
    ));
    std::fs::write(
        swarm.run.join("journal.jsonl"),
        format!("{}\n", crashed_journal.join("\n")),
    )
    .expect("write crashed journal");

    swarm.continued("agents_ended");

    let ends = swarm.events_named("end");
    assert_eq!(ends.len(), 2, "{ends:?}");
    assert_eq!(ends[0]["reason"], "interrupted", "{}", ends[0]);
    assert_eq!(
        ends[0]["at"].as_u64(),
        Some(part1_last_active),
        "synthetic end must close crashed part at last_event_at, not continue wall time: {}",
        ends[0]
    );

    let swarm_status = swarm.status();
    assert!(
        swarm_status.contains("\nlast_move\t1m ago\n"),
        "swarm status last_move must exclude 2h crash gap: {swarm_status}"
    );
}

#[test]
fn role_provider_overrides_are_validated() {
    let brief = "Work carefully.\n";
    let base = Swarm::new(&["exit 1", "exit 1"]);
    let brief_path = base.root.join("brief.md");
    std::fs::write(&brief_path, brief).expect("write brief");

    let missing_model = Swarm::new(&["exit 1", "exit 1"]).with(
        "agents",
        json!([
            { "name": "openai", "brief": brief_path },
            {
                "name": "claude",
                "brief": brief_path,
                "provider": "anthropic",
                "api_base": "https://api.anthropic.com/v1",
                "max_output_tokens": 16384,
            },
        ]),
    );
    assert!(
        missing_model
            .refuses("run", &[])
            .contains("switches provider to \"anthropic\" without model")
    );

    let defaulted_api_and_tokens = Swarm::new(&["exit 1", "exit 1"]).with(
        "agents",
        json!([
            { "name": "openai", "brief": brief_path },
            {
                "name": "claude",
                "brief": brief_path,
                "provider": "anthropic",
                "model": "claude-opus-4-6",
            },
        ]),
    );
    defaulted_api_and_tokens.add_account(
        "anthropic",
        r#"{"provider":"anthropic","api_key":"sk-ant-role-test"}"#,
    );
    defaulted_api_and_tokens.ended_failed("agents_ended");
    let defaulted_role_cfg: Value = serde_json::from_str(&read(
        &defaulted_api_and_tokens.run.join("agents/2/config.json"),
    ))
    .expect("claude role config");
    assert_eq!(
        defaulted_role_cfg["api_base"],
        "https://api.anthropic.com/v1"
    );
    assert_eq!(defaulted_role_cfg["max_output_tokens"], 32768);
    assert_eq!(defaulted_role_cfg["context_window_tokens"], 200000);

    let missing_account_login = Swarm::new(&["exit 1", "exit 1"]).with(
        "agents",
        json!([
            { "name": "openai", "brief": brief_path },
            {
                "name": "claude",
                "brief": brief_path,
                "provider": "anthropic",
                "model": "claude-opus-4-6",
            },
        ]),
    );
    let missing_acc_err = missing_account_login.refuses("run", &[]);
    assert!(
        missing_acc_err.contains("account \"anthropic\" has no login file")
            && missing_acc_err.contains("smenos auth login anthropic"),
        "{missing_acc_err}"
    );

    let top_anthropic_default_max = Swarm::new(&["exit 1"]).with("provider", json!("anthropic"));
    top_anthropic_default_max.add_account(
        "anthropic",
        r#"{"provider":"anthropic","api_key":"sk-ant-top"}"#,
    );
    top_anthropic_default_max.ended_failed("agents_ended");
    let top_anth_cfg: Value = serde_json::from_str(&read(
        &top_anthropic_default_max.run.join("agents/1/config.json"),
    ))
    .expect("top anthropic config");
    assert_eq!(top_anth_cfg["max_output_tokens"], 32768);
    assert_eq!(top_anth_cfg["context_window_tokens"], 200000);

    let escaping_symlink_swarm = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    let outside = escaping_symlink_swarm.root.join("outside.json");
    std::fs::write(&outside, r#"{"api_key":"sk-outside"}"#).expect("write outside");
    let openai_auth = escaping_symlink_swarm
        .root
        .join("smenos-config/accounts/openai/auth.json");
    std::fs::remove_file(&openai_auth).expect("remove default auth");
    std::os::unix::fs::symlink(&outside, &openai_auth).expect("symlink outside");
    assert!(
        escaping_symlink_swarm
            .refuses("run", &[])
            .contains("symlink outside its directory")
    );
}

#[test]
fn mixed_provider_roles_isolate_auth_directories_in_bwrap_and_propagate_config() {
    let swarm = Swarm::new(&[
        r#"
if [ -e "$ROOT/smenos-config/accounts/openai/auth.json" ] || [ -e "$ROOT/smenos-config/accounts/anthropic/auth.json" ]; then
    echo leaked > leak
fi
exit 1"#,
        r#"
if [ -e "$ROOT/smenos-config/accounts/anthropic/auth.json" ] || [ -e "$ROOT/smenos-config/accounts/openai/auth.json" ]; then
    echo leaked > leak
fi
exit 1"#,
    ]);
    let b1 = swarm.root.join("b1.md");
    let b2 = swarm.root.join("b2.md");
    std::fs::write(&b1, "OpenAI builder.\n").expect("b1");
    std::fs::write(&b2, "Claude breaker.\n").expect("b2");
    swarm.add_account(
        "openai",
        r#"{"provider":"openai-responses","api_key":"secret-openai"}"#,
    );
    swarm.add_account(
        "anthropic",
        r#"{"provider":"anthropic","api_key":"sk-ant-api03-secret"}"#,
    );

    let swarm = swarm.with("sandbox", json!("bwrap")).with(
        "agents",
        json!([
            { "name": "builder", "brief": b1 },
            {
                "name": "breaker",
                "brief": b2,
                "provider": "anthropic",
                "model": "claude-opus-5-5",
                "reasoning_effort": "max",
                "api_base": "https://api.anthropic.com/v1",
                "max_output_tokens": 16384,
            },
        ]),
    );

    swarm.ended_failed("agents_ended");

    assert!(!swarm.work(1, "leak").exists());
    assert!(!swarm.work(2, "leak").exists());

    let cfg1: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/config.json"))).expect("cfg1");
    assert_eq!(cfg1.get("provider"), None);
    assert_eq!(cfg1["api_base"], "https://model.invalid");
    assert_eq!(cfg1.get("auth_base"), None);
    assert_eq!(cfg1.get("auth_file"), None);
    assert_eq!(cfg1["proxy_socket"], "/run/smenos-proxy.sock");
    assert_eq!(cfg1.get("max_output_tokens"), None);
    assert_eq!(cfg1["context_window_tokens"], 272000);

    let cfg2: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/2/config.json"))).expect("cfg2");
    assert_eq!(cfg2["provider"], "anthropic");
    assert_eq!(cfg2["model"], "claude-opus-5-5");
    assert_eq!(cfg2["reasoning_effort"], "max");
    assert_eq!(cfg2["api_base"], "https://api.anthropic.com/v1");
    assert_eq!(cfg2.get("auth_base"), None);
    assert_eq!(cfg2.get("auth_file"), None);
    assert_eq!(cfg2["proxy_socket"], "/run/smenos-proxy.sock");
    assert_eq!(cfg2["max_output_tokens"], 16384);
    assert_eq!(cfg2["context_window_tokens"], 200000);
}

#[test]
fn continue_refuses_changing_a_kept_agents_provider_until_replaced() {
    let swarm = Swarm::new(&["exit 1"]);
    swarm.add_account(
        "anthropic",
        r#"{"provider":"anthropic","api_key":"sk-ant-api03-secret"}"#,
    );

    swarm.ended_failed("agents_ended");

    let swarm = swarm
        .with("provider", json!("anthropic"))
        .with("api_base", json!("https://api.anthropic.com/v1"))
        .with("max_output_tokens", json!(16384));

    assert!(
        swarm
            .refuses("continue", &[])
            .contains("agent 1 ran with provider \"openai-responses\" and is now \"anthropic\"")
    );

    std::fs::create_dir_all(swarm.run.join("agents/1/state")).expect("create state dir");
    std::fs::write(
        swarm.run.join("agents/1/state/state.json"),
        r#"{"provider":"openai-responses"}"#,
    )
    .expect("write state");
    std::fs::remove_file(swarm.run.join("agents/1/config.json")).expect("remove agent config");
    assert!(
        swarm
            .refuses("continue", &[])
            .contains("agent 1 ran with provider \"openai-responses\" and is now \"anthropic\"")
    );

    swarm.replace(1);
    swarm.continued("agents_ended");

    let cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/config.json"))).expect("cfg");
    assert_eq!(cfg["provider"], "anthropic");
    assert_eq!(cfg["max_output_tokens"], 16384);
}

#[test]
fn rapid_exit_zero_backs_off_exponentially_and_wakes_immediately_on_inbox() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
count=$(wc -l < starts)
case "$count" in
1)
    exit 0
    ;;
2)
    cat "$session"/inbox/*-continue.md > continue_2
    rm -f "$session"/inbox/*.md
    exit 0
    ;;
3)
    cat "$session"/inbox/*-continue.md > continue_3
    rm -f "$session"/inbox/*.md
    echo "hold wake 1" > answer
    submit answer > /dev/null
    exit 0
    ;;
4)
    cat "$session"/inbox/*-continue.md > continue_4
    ls "$session"/inbox > inbox_4
    rm -f "$session"/inbox/*.md
    touch "$ROOT/agent1_woken"
    exit 0
    ;;
*)
    exit 1
    ;;
esac
"#])
    .with("minutes", json!(5.0))
    .with_continue_wait(Some(1));

    let child = swarm.spawn();
    wait_for("agent 1 third backoff exit", || {
        swarm.package.join("started-wake").exists()
            && swarm
                .events_named("agent_exit")
                .iter()
                .filter(|event| event["agent"] == 1 && event["exit"] == 0)
                .count()
                >= 3
    });
    let before_wake = Instant::now();
    std::fs::write(swarm.package.join("open-wake"), "").expect("release wake judge");
    wait_for("agent 1 woken by inbox", || {
        swarm.root.join("agent1_woken").exists()
    });
    let wake_elapsed = before_wake.elapsed();
    assert!(
        wake_elapsed < Duration::from_secs(3),
        "expected immediate inbox wake well before 4s backoff, took {wake_elapsed:?}"
    );

    let output = finished(child);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");

    let agent1_exits: Vec<Value> = swarm
        .events_named("agent_exit")
        .into_iter()
        .filter(|event| event["agent"] == 1)
        .collect();
    assert_eq!(agent1_exits.len(), 5, "{agent1_exits:?}");
    assert_eq!(agent1_exits[0]["then"], "continue");
    assert_eq!(agent1_exits[0]["wait_seconds"], 1);
    assert_eq!(agent1_exits[1]["then"], "continue");
    assert_eq!(agent1_exits[1]["wait_seconds"], 2);
    assert_eq!(agent1_exits[2]["then"], "continue");
    assert_eq!(agent1_exits[2]["wait_seconds"], 4);
    assert_eq!(agent1_exits[3]["then"], "continue");
    assert_eq!(agent1_exits[3]["wait_seconds"], 1);
    assert_eq!(agent1_exits[4]["then"], "ended");

    let expected_backoff_msg = "The run continues. Do not end your turn just to wait, poll, or reset context (ending a turn does not reset $SMENOS_SESSION/transcript.json); pick concrete work consistent with your role and work in work/.\n";
    assert_eq!(read(&swarm.work(1, "continue_2")), expected_backoff_msg);
    assert_eq!(read(&swarm.work(1, "continue_3")), expected_backoff_msg);
    assert_eq!(read(&swarm.work(1, "continue_4")), "The run continues.\n");

    let finish_while_waiting = Swarm::new(&["echo start >> starts\nexit 0"])
        .with("minutes", json!(2.03))
        .with_continue_wait(None);
    finish_while_waiting.ended("agents_finished");
    assert_eq!(
        finish_while_waiting.events_named("agent_start").len(),
        1,
        "agent must transition to finished instead of respawning after continue_minutes_min"
    );
    let default_exits = finish_while_waiting.events_named("agent_exit");
    assert_eq!(default_exits.len(), 1, "{default_exits:?}");
    assert_eq!(default_exits[0]["then"], "continue");
    assert_eq!(default_exits[0]["wait_seconds"], 10);
    let finished_events = finish_while_waiting.events_named("agent_finished");
    assert_eq!(finished_events.len(), 1, "{finished_events:?}");
    assert_eq!(finished_events[0]["agent"], 1);
    let finish_status = finish_while_waiting.status();
    assert!(
        finish_status.ends_with("1\t-\tmodel-under-test\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{finish_status}"
    );
}

#[test]
fn status_reports_agent_idle_and_stall_visibility() {
    let swarm = Swarm::new(&[
        "exit 0",
        r#"
now=$(date +%s)
printf '{"event":"tool","at":%s,"command":"ls","exit":0,"killed":false,"seconds":0}\n' "$now" >> "$session/journal.jsonl"
touch "$ROOT/agent2_ready"
idle
"#,
    ])
    .with("minutes", json!(1.0));

    let mut child = swarm.spawn();
    wait_for("agent 1 finished and agent 2 ready", || {
        swarm.root.join("agent2_ready").exists()
            && swarm
                .events_named("agent_exit")
                .iter()
                .any(|event| event["agent"] == 1 && event["then"] == "finished")
    });

    let live_status = swarm.status();
    assert!(
        live_status.contains(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\t-\tmodel-under-test\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n\
             2\t-\tmodel-under-test\trunning\t1\t$0.00\t0\t0\t-\t0m\t-\n"
        ),
        "{live_status}"
    );

    signal(&child, "INT");
    exited(&mut child);
    swarm.wait_end("interrupted");

    let ended_status = swarm.status();
    assert!(
        ended_status.ends_with(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\t-\tmodel-under-test\tfinished\t1\t$0.00\t0\t0\t-\t-\t-\n\
             2\t-\tmodel-under-test\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{ended_status}"
    );

    let stalled = Swarm::new(&["exit 1", "exit 1", "exit 1"]);
    stalled.ended_failed("agents_ended");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs();
    let stalled_epochs = json!([
        {
            "agent": 1,
            "model": "model-under-test",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        },
        {
            "agent": 2,
            "model": "model-under-test",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        },
        {
            "agent": 3,
            "model": "model-under-test",
            "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            "input_tokens": 0,
            "cached_input_tokens": 0,
            "output_tokens": 0,
        },
    ]);
    let journal = [
        json!({
            "event": "start",
            "at": now - 2000,
            "ends_at": now + 600,
            "agents": 3,
            "isolated": false,
            "sandbox": "none",
            "agent_epochs": stalled_epochs,
        }),
        json!({ "event": "agent_start", "at": now - 2000, "agent": 1, "start": 1 }),
        json!({ "event": "agent_start", "at": now - 2000, "agent": 2, "start": 1 }),
        json!({ "event": "agent_start", "at": now - 1320, "agent": 3, "start": 1 }),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    std::fs::write(stalled.run.join("journal.jsonl"), format!("{journal}\n"))
        .expect("write journal");
    std::fs::write(
        stalled.run.join("agents/1/journal.jsonl"),
        format!(
            "{}\n",
            json!({ "event": "tool", "at": now - 1500, "command": "sleep", "exit": 0 })
        ),
    )
    .expect("write agent 1 journal");
    std::fs::write(
        stalled.run.join("agents/2/journal.jsonl"),
        format!(
            "{}\n",
            json!({ "event": "model", "at": now - 120, "input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0 })
        ),
    )
    .expect("write agent 2 journal");
    let _ = std::fs::remove_file(stalled.run.join("agents/3/journal.jsonl"));

    let _stalled_lock = std::fs::File::open(&stalled.run).expect("open stalled run");
    _stalled_lock
        .try_lock()
        .expect("lock stalled run as live supervisor");
    let stalled_status = stalled.status();
    assert!(
        stalled_status.ends_with(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\t-\tmodel-under-test\trunning\t1\t$0.00\t0\t0\t-\t25m (stalled)\t-\n\
             2\t-\tmodel-under-test\trunning\t1\t$0.00\t0\t0\t-\t2m\t-\n\
             3\t-\tmodel-under-test\trunning\t1\t$0.00\t0\t0\t-\t22m (stalled)\t-\n"
        ),
        "{stalled_status}"
    );

    let continued_journal = format!(
        "{journal}\n{}\n{}\n{}\n",
        json!({ "event": "end", "at": now - 200, "reason": "interrupted", "spend_dollars": 0.0 }),
        json!({
            "event": "start",
            "at": now - 10,
            "ends_at": now + 600,
            "agents": 3,
            "isolated": false,
            "sandbox": "none",
            "agent_epochs": stalled_epochs,
        }),
        json!({ "event": "agent_start", "at": now - 10, "agent": 1, "start": 2 }),
    );
    std::fs::write(stalled.run.join("journal.jsonl"), continued_journal)
        .expect("write continued journal");

    let continued_status = stalled.status();
    drop(_stalled_lock);
    assert!(
        continued_status.contains("\n1\t-\tmodel-under-test\trunning\t2\t$0.00\t0\t0\t-\t0m\t-\n"),
        "continued agent with fresh agent_start must not falsely stall on prior part journal: {continued_status}"
    );
    assert!(
        continued_status.contains("\n2\t-\tmodel-under-test\trunning\t1\t$0.00\t0\t0\t-\t0m\t-\n"),
        "continued agent before agent_start must floor idle at part start rather than leaking prior part journal: {continued_status}"
    );
}

#[test]
fn openrouter_provider_config_validation_mixed_bwrap_and_continue_refusal() {
    let brief = "Work carefully.\n";
    let base = Swarm::new(&["exit 1", "exit 1"]);
    let brief_path = base.root.join("brief.md");
    std::fs::write(&brief_path, brief).expect("write brief");

    let role_missing_model = Swarm::new(&["exit 1", "exit 1"]).with(
        "agents",
        json!([
            { "name": "openai", "brief": brief_path },
            {
                "name": "openrouter",
                "brief": brief_path,
                "provider": "openrouter",
                "api_base": "https://openrouter.ai/api/v1",
            },
        ]),
    );
    assert!(
        role_missing_model
            .refuses("run", &[])
            .contains("switches provider to \"openrouter\" without model")
    );

    let swarm = Swarm::new(&[
        r#"
if [ -e "$ROOT/smenos-config/accounts/openai/auth.json" ] || [ -e "$ROOT/smenos-config/accounts/anthropic/auth.json" ] || [ -e "$ROOT/smenos-config/accounts/openrouter/auth.json" ]; then
    echo leaked > leak
fi
exit 1"#,
        r#"
if [ -e "$ROOT/smenos-config/accounts/anthropic/auth.json" ] || [ -e "$ROOT/smenos-config/accounts/openai/auth.json" ] || [ -e "$ROOT/smenos-config/accounts/openrouter/auth.json" ]; then
    echo leaked > leak
fi
exit 1"#,
        r#"
if [ -e "$ROOT/smenos-config/accounts/openrouter/auth.json" ] || [ -e "$ROOT/smenos-config/accounts/openai/auth.json" ] || [ -e "$ROOT/smenos-config/accounts/anthropic/auth.json" ]; then
    echo leaked > leak
fi
exit 1"#,
    ]);
    let b1 = swarm.root.join("b1.md");
    let b2 = swarm.root.join("b2.md");
    let b3 = swarm.root.join("b3.md");
    std::fs::write(&b1, "OpenAI builder.\n").expect("b1");
    std::fs::write(&b2, "Claude breaker.\n").expect("b2");
    std::fs::write(&b3, "OpenRouter explorer.\n").expect("b3");
    swarm.add_account(
        "openai",
        r#"{"provider":"openai-responses","api_key":"secret-openai"}"#,
    );
    swarm.add_account(
        "anthropic",
        r#"{"provider":"anthropic","api_key":"sk-ant-api03-secret"}"#,
    );
    swarm.add_account(
        "openrouter",
        r#"{"provider":"openrouter","api_key":"sk-or-v1-secret"}"#,
    );

    let swarm = swarm.with("sandbox", json!("bwrap")).with(
        "agents",
        json!([
            { "name": "builder", "brief": b1 },
            {
                "name": "breaker",
                "brief": b2,
                "provider": "anthropic",
                "model": "claude-opus-5-5",
                "reasoning_effort": "max",
                "api_base": "https://api.anthropic.com/v1",
                "max_output_tokens": 16384,
            },
            {
                "name": "explorer",
                "brief": b3,
                "provider": "openrouter",
                "model": "deepseek/deepseek-v1.4-flash-1017",
                "reasoning_effort": "high",
                "api_base": "https://openrouter.ai/api/v1",
            },
        ]),
    );

    swarm.ended_failed("agents_ended");

    assert!(!swarm.work(1, "leak").exists());
    assert!(!swarm.work(2, "leak").exists());
    assert!(!swarm.work(3, "leak").exists());

    let cfg3: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/3/config.json"))).expect("cfg3");
    assert_eq!(cfg3["provider"], "openrouter");
    assert_eq!(cfg3["model"], "deepseek/deepseek-v1.4-flash-1017");
    assert_eq!(cfg3["reasoning_effort"], "high");
    assert_eq!(cfg3["api_base"], "https://openrouter.ai/api/v1");
    assert_eq!(cfg3.get("auth_base"), None);
    assert_eq!(cfg3.get("auth_file"), None);
    assert_eq!(cfg3["proxy_socket"], "/run/smenos-proxy.sock");
    assert_eq!(cfg3.get("max_output_tokens"), None);
    assert_eq!(cfg3["context_window_tokens"], 128000);

    let cont = Swarm::new(&["exit 1"]);
    cont.add_account(
        "openrouter",
        r#"{"provider":"openrouter","api_key":"sk-or-v1-secret"}"#,
    );
    cont.ended_failed("agents_ended");

    let cont = cont
        .with("provider", json!("openrouter"))
        .with("model", json!("deepseek/deepseek-v1.4-flash-1017"))
        .with("api_base", json!("https://openrouter.ai/api/v1"));
    assert!(
        cont.refuses("continue", &[])
            .contains("agent 1 ran with provider \"openai-responses\" and is now \"openrouter\"")
    );

    cont.replace(1);
    cont.continued("agents_ended");
    let cfg: Value =
        serde_json::from_str(&read(&cont.run.join("agents/1/config.json"))).expect("cfg");
    assert_eq!(cfg["provider"], "openrouter");
    assert_eq!(cfg.get("max_output_tokens"), None);
    assert_eq!(cfg["context_window_tokens"], 128000);
}
