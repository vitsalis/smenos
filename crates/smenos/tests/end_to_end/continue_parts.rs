use super::*;

#[test]
fn a_continued_run_keeps_its_results_its_record_and_its_sessions() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1) echo 5 > answer; submit answer > /dev/null; await judged 1; exit 1;;
2) cat "$session"/inbox/*-continues.md > continued
   cp "$session/config.json" "$session/prompt.md" .
   results > listing
   for answer in 7 3; do echo "$answer" > answer; n=$(submit answer); echo "$n" >> submitted; await judged "$n"; done
   exit 1;;
esac"#])
    .starting_record("9\n");
    swarm.ended("agents_ended");
    let kept = |swarm: &Swarm| {
        [
            read(&swarm.run.join("results/package/0.json")),
            read(&swarm.run.join("results/1/1.json")),
            read(&swarm.run.join("agents/1/task.md")),
        ]
    };
    let before = kept(&swarm);
    let swarm = swarm.with("model", json!("model-two"));
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.names(),
        [
            "start",
            "result",
            "record",
            "agent_start",
            "submission",
            "result",
            "record",
            "agent_exit",
            "end",
            "start",
            "agent_start",
            "submission",
            "result",
            "submission",
            "result",
            "record",
            "agent_exit",
            "end"
        ]
    );
    for start in swarm.events_named("start") {
        assert_eq!(start["agents"], 1);
        assert!(start.get("isolated").is_none());
        assert!(start.get("sharing").is_none());
        assert_eq!(start["sandbox"], "none");
        assert_eq!(start["names"], json!([null]));
    }
    assert_eq!(before, kept(&swarm));
    assert_eq!(read(&swarm.work(1, "continued")), "The run continues.\n");
    let config: Value =
        serde_json::from_str(&read(&swarm.work(1, "config.json"))).expect("a configuration");
    assert_eq!(config["model"], "model-two");
    assert_eq!(read(&swarm.work(1, "prompt.md")), BUILTIN_PROMPT);
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tfeedback\n\
         1\tvalid\t5\trecord\t\"ok\"\n"
    );
    assert_eq!(read(&swarm.work(1, "submitted")), "2\n3\n");
    let records: Vec<u64> = swarm
        .events_named("record")
        .iter()
        .map(|event| event["number"].as_u64().expect("a number"))
        .collect();
    assert_eq!(records, [0, 1, 3]);
    assert_eq!(read(&swarm.run.join("record/answer")), "3\n");
    assert_eq!(swarm.agent_starts(), [json!([1, 1]), json!([1, 2])]);
    let status = swarm.status();
    assert!(status.starts_with("run\tended: agents_ended\n"), "{status}");
    assert!(status.contains("\nsubmissions\t3\n"), "{status}");
    assert!(
        status.ends_with(
            "1\t-\tmodel-two\tended: exit 1 after 0 restarts\t2\t$0.00\t3\t3\t3\t-\tnone\n"
        ),
        "{status}"
    );
}

#[test]
fn a_continued_run_refreshes_task_md_for_kept_sessions() {
    let swarm = Swarm::new(&["touch kept; exit 1", "exit 1"]);
    let brief_one = swarm.brief("one.md", b"Try primes first.\n");
    let swarm = swarm.with("agents", json!([{ "name": "scout", "brief": brief_one }]));
    swarm.ended_failed("agents_ended");
    let first = read(&swarm.run.join("agents/1/task.md"));
    assert!(first.starts_with(PROBLEM), "{first}");
    assert!(!first.contains("You are agent"), "{first}");
    assert!(
        first.contains(
            "\n- A reply without a tool call ends your work: no message tells you to continue.\n"
        ),
        "{first}"
    );
    assert!(
        first.ends_with("\n\n## Brief\n\nTry primes first.\n"),
        "{first}"
    );

    std::fs::write(swarm.package.join("brief.md"), "Find the largest number.\n")
        .expect("change the problem");
    let brief_one_next = swarm.brief("one-next.md", b"Try even numbers.\n");
    let brief_two = swarm.brief("two.md", b"Try odd numbers.\n");
    let swarm = swarm.with("minutes", json!(5.0)).with(
        "agents",
        json!([
            { "name": "scout", "brief": brief_one_next },
            { "name": "builder", "brief": brief_two },
        ]),
    );
    swarm.continued("agents_ended");
    assert!(swarm.work(1, "kept").exists());
    let second = read(&swarm.run.join("agents/1/task.md"));
    assert!(second.starts_with("Find the largest number.\n"), "{second}");
    assert!(!second.contains(PROBLEM), "{second}");
    assert!(!second.contains("You are agent"), "{second}");
    assert!(
        second.contains(
            "\n- A reply without a tool call does not end your work: a message then tells you to continue, until the last 2 min of the run.\n"
        ),
        "{second}"
    );
    assert!(
        second.ends_with("\n\n## Brief\n\nTry even numbers.\n"),
        "{second}"
    );
    assert!(!second.contains("Try primes first."), "{second}");
    assert!(!second.contains("Try odd numbers."), "{second}");
    let agent_two = read(&swarm.run.join("agents/2/task.md"));
    assert!(
        agent_two.starts_with("Find the largest number.\n"),
        "{agent_two}"
    );
    assert!(!agent_two.contains("You are agent"), "{agent_two}");
    assert!(
        agent_two.ends_with("\n\n## Brief\n\nTry odd numbers.\n"),
        "{agent_two}"
    );

    let swarm = swarm.with("minutes", json!(1.0));
    swarm.continued("agents_ended");
    let third = read(&swarm.run.join("agents/1/task.md"));
    assert!(third.starts_with("Find the largest number.\n"), "{third}");
    assert!(!third.contains("You are agent"), "{third}");
    assert!(
        third.contains(
            "\n- A reply without a tool call ends your work: no message tells you to continue.\n"
        ),
        "{third}"
    );
    assert!(
        third.ends_with("\n\n## Brief\n\nTry even numbers.\n"),
        "{third}"
    );
}

#[test]
fn a_continued_run_notifies_kept_sessions_when_task_md_changes() {
    let script = r#"
echo start >> starts
n=$(wc -l < starts)
if ls "$session"/inbox/*-continues.md >/dev/null 2>&1; then
  cat "$session"/inbox/*-continues.md > "continues-$n"
  rm "$session"/inbox/*-continues.md
fi
exit 1"#;
    let unchanged = "The run continues.\n";
    let changed = "The run continues. Your task instructions in $SMENOS_SESSION/task.md changed; read $SMENOS_SESSION/task.md before your next step.\n";

    let swarm = Swarm::new(&[script, script, script]);
    let brief_one = swarm.brief("one.md", b"Try primes.\n");
    let brief_two = swarm.brief("two.md", b"Try squares.\n");
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "scout", "brief": &brief_one },
            { "name": "builder", "brief": &brief_two },
        ]),
    );
    swarm.ended_failed("agents_ended");
    assert!(!swarm.work(1, "continues-1").exists());
    assert!(!swarm.work(2, "continues-1").exists());

    let swarm = swarm.with("model", json!("model-two"));
    swarm.continued("agents_ended");
    assert_eq!(read(&swarm.work(1, "continues-2")), unchanged);
    assert_eq!(read(&swarm.work(2, "continues-2")), unchanged);

    std::fs::write(&brief_one, "   \n").expect("blank brief one");
    let error = swarm.refuses("continue", &[]);
    assert!(
        error.contains(&format!(
            "{} is blank; write the brief of agent \"scout\" in it",
            brief_one.display()
        )),
        "{error}"
    );

    std::fs::write(&brief_one, "Try even numbers.\n").expect("update brief one");
    swarm.continued("agents_ended");
    assert_eq!(read(&swarm.work(1, "continues-3")), changed);
    assert_eq!(read(&swarm.work(2, "continues-3")), unchanged);
    let task_one = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task_one.ends_with("\n\n## Brief\n\nTry even numbers.\n"),
        "{task_one}"
    );

    std::fs::write(swarm.package.join("brief.md"), "Find the largest number.\n")
        .expect("update problem");
    swarm.continued("agents_ended");
    for agent in [1, 2] {
        assert_eq!(read(&swarm.work(agent, "continues-4")), changed);
        let task = read(&swarm.run.join(format!("agents/{agent}/task.md")));
        assert!(task.starts_with("Find the largest number.\n"), "{task}");
    }

    let brief_three = swarm.brief("three.md", b"Try cubes.\n");
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "scout", "brief": &brief_one },
            { "name": "builder", "brief": &brief_two },
            { "name": "verifier", "brief": &brief_three },
        ]),
    );
    swarm.continued("agents_ended");
    assert_eq!(read(&swarm.work(1, "continues-5")), unchanged);
    assert_eq!(read(&swarm.work(2, "continues-5")), unchanged);
    assert!(!swarm.work(3, "continues-1").exists());
}

#[test]
fn a_continued_run_protects_kept_sessions_against_role_changes_until_replaced() {
    let swarm = Swarm::new(&["exit 1", "exit 1", "exit 1"]);
    let scout_brief = swarm.brief("scout.md", b"Explore widely.\n");
    let builder_brief = swarm.brief("builder.md", b"Build carefully.\n");
    let critic_brief = swarm.brief("critic.md", b"Find flaws.\n");
    let swarm = swarm.with(
        "agents",
        json!([
            { "name": "scout", "brief": &scout_brief },
            { "name": "builder", "brief": &builder_brief },
        ]),
    );
    swarm.ended_failed("agents_ended");
    assert_eq!(
        swarm.events_named("start")[0]["names"],
        json!(["scout", "builder"])
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput\n\
             1\tscout\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             2\tbuilder\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    let events_before = swarm.events().len();
    let shifted = swarm.with(
        "agents",
        json!([
            { "name": "scout", "count": 2, "brief": &scout_brief },
            { "name": "builder", "brief": &builder_brief },
        ]),
    );
    let error = shifted.refuses("continue", &[]);
    assert!(
        error.contains(&format!(
            "agent 2 ran as \"builder\" and is now \"scout\"; keep its name in agents, or run `smenos replace {} 2` first",
            shifted.run.display()
        )),
        "{error}"
    );
    assert_eq!(shifted.events().len(), events_before);
    assert!(!shifted.run.join("agents/3").exists());

    let mut swarm = shifted.with(
        "agents",
        json!([
            { "name": "scout", "brief": &scout_brief },
            { "name": "builder", "brief": &builder_brief },
            { "name": "scout", "brief": &scout_brief },
        ]),
    );
    swarm.config_write();
    let pre_continue_status = swarm.status();
    assert!(
        pre_continue_status.ends_with(
            "1\tscout\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             2\tbuilder\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n\
             3\t-\tmodel-under-test\tstopped\t0\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{pre_continue_status}"
    );
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.events_named("start")[1]["names"],
        json!(["scout", "builder", "scout"])
    );
    let agent_three_task = read(&swarm.run.join("agents/3/task.md"));
    assert!(
        !agent_three_task.contains("You are agent"),
        "{agent_three_task}"
    );
    assert!(
        agent_three_task.ends_with("\n\n## Brief\n\nExplore widely.\n"),
        "{agent_three_task}"
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\tscout\tmodel-under-test\tended: exit 1 after 0 restarts\t2\t$0.00\t0\t0\t-\t-\tnone\n\
             2\tbuilder\tmodel-under-test\tended: exit 1 after 0 restarts\t2\t$0.00\t0\t0\t-\t-\tnone\n\
             3\tscout\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    let saved_agents = swarm.config["agents"].clone();
    swarm.config["agents"] = json!(3);
    let error = swarm.refuses("continue", &[]);
    assert!(
        error.contains(&format!(
            "agent 1 ran as \"scout\" and now has no name; keep its name in agents, or run `smenos replace {} 1` first",
            swarm.run.display()
        )),
        "{error}"
    );
    swarm.config["agents"] = saved_agents;

    swarm.replace(2);
    let mut swarm = swarm.with(
        "agents",
        json!([
            { "name": "scout", "brief": &scout_brief },
            { "name": "critic", "brief": &critic_brief },
            { "name": "scout", "brief": &scout_brief },
        ]),
    );
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.events_named("start")[2]["names"],
        json!(["scout", "critic", "scout"])
    );
    let agent_two_task = read(&swarm.run.join("agents/2/task.md"));
    assert!(
        !agent_two_task.contains("You are agent"),
        "{agent_two_task}"
    );
    assert!(
        agent_two_task.ends_with("\n\n## Brief\n\nFind flaws.\n"),
        "{agent_two_task}"
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\tscout\tmodel-under-test\tended: exit 1 after 0 restarts\t3\t$0.00\t0\t0\t-\t-\tnone\n\
             2\tcritic\tmodel-under-test\tended: exit 1 after 0 restarts\t3\t$0.00\t0\t0\t-\t-\tnone\n\
             3\tscout\tmodel-under-test\tended: exit 1 after 0 restarts\t2\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    for agent in [1, 2, 3] {
        swarm.replace(agent);
    }
    swarm.config["agents"] = json!(3);
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.events_named("start")[3]["names"],
        json!([null, null, null])
    );
    let agent_one_task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        !agent_one_task.contains("You are agent"),
        "{agent_one_task}"
    );
    assert!(!agent_one_task.contains("## Brief"), "{agent_one_task}");
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t4\t$0.00\t0\t0\t-\t-\tnone\n\
             2\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t4\t$0.00\t0\t0\t-\t-\tnone\n\
             3\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t3\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    let no_roles = Swarm::new(&["exit 1", "exit 1"]);
    let scout = no_roles.brief("scout.md", b"Explore.\n");
    let builder = no_roles.brief("builder.md", b"Build.\n");
    no_roles.ended_failed("agents_ended");
    assert_eq!(
        no_roles.events_named("start")[0]["names"],
        json!([null, null])
    );

    let no_roles = no_roles.with(
        "agents",
        json!([
            { "name": "scout", "brief": &scout },
            { "name": "builder", "brief": &builder },
        ]),
    );
    let error = no_roles.refuses("continue", &[]);
    assert!(
        error.contains(&format!(
            "agent 1 ran without a name and is now \"scout\"; omit its name, or run `smenos replace {} 1` first",
            no_roles.run.display()
        )),
        "{error}"
    );
    no_roles.replace(1);
    let error = no_roles.refuses("continue", &[]);
    assert!(
        error.contains(&format!(
            "agent 2 ran without a name and is now \"builder\"; omit its name, or run `smenos replace {} 2` first",
            no_roles.run.display()
        )),
        "{error}"
    );
    no_roles.replace(2);
    no_roles.continued("agents_ended");
    assert_eq!(
        no_roles.events_named("start")[1]["names"],
        json!(["scout", "builder"])
    );
    let status = no_roles.status();
    assert!(
        status.ends_with(
            "1\tscout\tmodel-under-test\tended: exit 1 after 0 restarts\t2\t$0.00\t0\t0\t-\t-\tnone\n\
             2\tbuilder\tmodel-under-test\tended: exit 1 after 0 restarts\t2\t$0.00\t0\t0\t-\t-\tnone\n"
        ),
        "{status}"
    );

    let journal_path = no_roles.run.join("journal.jsonl");
    let broken =
        read(&journal_path).replace(r#""names":["scout","builder"]"#, r#""names":["scout"]"#);
    std::fs::write(&journal_path, broken).expect("rewrite journal");
    let error = no_roles.refuses("continue", &[]);
    assert!(
        error.contains("has 1 names for 2 agents; fix that event to list one name per agent"),
        "{error}"
    );
}

#[test]
fn a_run_that_never_ran_or_still_runs_is_not_continued_and_status_shows_the_current_part() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
[ "$(wc -l < starts)" -eq 1 ] && exit 1
touch second
idle"#]);
    for (name, arguments) in [("continue", &[][..]), ("replace", &["1"][..])] {
        let error = swarm.refuses(name, arguments);
        assert!(
            error.contains("never ran; start it with `smenos run`"),
            "{error}"
        );
    }
    assert!(!swarm.run.join("journal.jsonl").exists());
    swarm.ended_failed("agents_ended");
    let child = swarm.start("continue");
    wait_for("the second start", || swarm.work(1, "second").exists());
    let status = swarm.status();
    assert!(status.starts_with("run\trunning\n"), "{status}");
    assert!(
        status.ends_with("1\t-\tmodel-under-test\trunning\t2\t$0.00\t0\t0\t-\t0m\t-\n"),
        "{status}"
    );
    for (name, arguments, refusal) in [
        ("continue", &[][..], "a supervisor is already running"),
        ("run", &[][..], "a supervisor is already running"),
    ] {
        let error = swarm.refuses(name, arguments);
        assert!(error.contains(refusal), "{error}");
    }
    assert!(swarm.run.join("agents/1").exists());
    signal(&child, "TERM");
    finished(child);
    wait_for("the end of the part", || {
        swarm.events_named("end").len() == 2
    });
    assert_eq!(swarm.last_end()["reason"], "interrupted");
    let status = swarm.status();
    assert!(status.starts_with("run\tended: interrupted\n"), "{status}");
    assert!(
        status.ends_with("1\t-\tmodel-under-test\tstopped\t2\t$0.00\t0\t0\t-\t-\t-\n"),
        "{status}"
    );
}

#[test]
fn a_run_whose_supervisor_was_killed_is_continued_and_its_numbered_submission_judged() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo gate > answer
  echo $$ > $ROOT/pid
  submit answer > number
  exec sleep 100000
fi
await judged 1
exit 1"#]);
    swarm.config_write();
    let mut supervisor = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
        .env("SMENOS_TEST_AGENT_PROGRAM", swarm.root.join("agent.sh"))
        .args(["supervise", "run"])
        .arg(&swarm.run)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("start the supervisor");
    wait_for("the submission's number", || {
        swarm.work(1, "number").exists() && read(&swarm.work(1, "number")) == "1\n"
    });
    wait_for("the judge", || {
        swarm.run.join("judge/1/submission").exists()
    });
    signal(&supervisor, "KILL");
    exited(&mut supervisor);
    let killed = Command::new("kill")
        .args(["-s", "KILL", read(&swarm.root.join("pid")).trim()])
        .status()
        .expect("run kill");
    assert!(killed.success());
    assert!(swarm.events_named("end").is_empty());
    let crashed = swarm.status();
    assert!(crashed.starts_with("run\tcrashed\n"), "{crashed}");
    assert!(
        crashed.ends_with("1\t-\tmodel-under-test\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{crashed}"
    );
    assert!(swarm.run.join("judge/1").exists());
    std::fs::write(swarm.package.join("open"), "").expect("open the gate");
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.names(),
        [
            "start",
            "agent_start",
            "submission",
            "end",
            "start",
            "agent_start",
            "result",
            "record",
            "agent_exit",
            "end"
        ]
    );
    assert_eq!(swarm.events_named("end")[0]["reason"], "interrupted");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 1.0));
    assert_eq!(read(&swarm.run.join("record/answer")), "gate\n");
    assert_eq!(swarm.agent_starts(), [json!([1, 1]), json!([1, 2])]);
}

#[test]
fn a_continued_run_may_have_more_agents_but_not_fewer_nor_another_sharing_or_sandbox() {
    let mut swarm = Swarm::new(&["exit 1", "exit 1", "exit 1"])
        .with("agents", json!(2))
        .with("baton", json!("observe"));
    swarm.ended_failed("agents_ended");
    let events = swarm.events().len();
    for (key, value, refusal) in [
        (
            "agents",
            json!(1),
            "agents is 1 but the run had 2; the results and the spend of every agent stay in the run, so agents may grow, never shrink: set it to 2 or more",
        ),
        (
            "sandbox",
            json!("bwrap"),
            "sandbox is \"bwrap\" but the run started with \"none\"",
        ),
    ] {
        let before = swarm.config[key].clone();
        swarm.config[key] = value;
        let error = swarm.refuses("continue", &[]);
        assert!(error.contains(refusal), "{error}");
        swarm.config[key] = before;
    }
    assert_eq!(swarm.events().len(), events);
    let swarm = swarm.with("agents", json!(3));
    swarm.continued("agents_ended");
    assert_eq!(swarm.events_named("start")[1]["agents"], 3);
    let task = read(&swarm.run.join("agents/3/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    assert!(!task.contains("You are agent"), "{task}");
    assert!(
        task.contains(
            "\n- A reply without a tool call ends your work: no message tells you to continue.\n"
        ),
        "{task}"
    );
    let first = read(&swarm.run.join("agents/1/task.md"));
    assert!(first.contains(END_FACT), "{first}");
    assert!(!first.contains("You are agent"), "{first}");
    for agent in [1, 2] {
        let names = inbox_names(&swarm, agent);
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].ends_with("-continues.md"), "{names:?}");
    }
    assert_eq!(inbox_names(&swarm, 3), Vec::<String>::new());
    assert_eq!(
        swarm.agent_starts(),
        [
            json!([1, 1]),
            json!([1, 2]),
            json!([2, 1]),
            json!([2, 2]),
            json!([3, 1])
        ]
    );
    assert!(swarm.status().ends_with(
        "3\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t1\t$0.00\t0\t0\t-\t-\tnone\n"
    ));
}

#[test]
fn the_budget_is_for_every_part_and_a_replaced_session_still_counts() {
    let script = format!(
        r#"
echo start >> starts
{MODEL_CALL}
[ "$(wc -l < starts)" -eq 2 ] && idle
echo 5 > answer; submit answer > /dev/null
exit 1"#
    );
    let swarm = Swarm::new(&[&script])
        .with("context_window_tokens", json!(10_000_000))
        .with("budget_dollars", json!(1.0));
    swarm.ended("agents_ended");
    assert_eq!(swarm.end()["spend_dollars"], 0.5);
    swarm.continued("budget");
    assert_eq!(swarm.last_end()["spend_dollars"], 1.0);
    let refusal = "the run has spent $1.00 and budget_dollars is 1; raise budget_dollars in";
    let error = swarm.refuses("continue", &[]);
    assert!(error.contains(refusal), "{error}");
    let events = swarm.events().len();
    let replaced = swarm.replace(1);
    assert_eq!(
        replaced,
        format!(
            "smenos: removed the session of agent 1 ({}); the agent starts fresh at the next `smenos continue`\n",
            swarm.run.join("agents/1").display()
        )
    );
    assert!(!swarm.run.join("agents/1").exists());
    assert!(!swarm.run.join("replaced").exists());
    let event = swarm.events().pop().expect("an event");
    assert_eq!(swarm.events().len(), events + 1);
    assert_eq!(event["event"], "agent_replaced");
    assert_eq!(event["agent"], 1);
    assert_eq!(event["dollars"], 1.0);
    assert!(event.get("session").is_none(), "{event}");
    for (agent, refusal) in [
        ("1", "agent 1 has no session in"),
        ("7", "agent 7 has no session in"),
        ("one", "\"one\" is not an agent's number"),
    ] {
        let error = swarm.refuses("replace", &[agent]);
        assert!(error.contains(refusal), "{error}");
    }
    let error = swarm.refuses("continue", &[]);
    assert!(error.contains(refusal), "{error}");
    let status = swarm.status();
    assert!(status.starts_with("run\tended: budget\n"), "{status}");
    assert!(status.contains("\nspend\t$1.00 / $1.00\n"), "{status}");
    assert!(
        status.ends_with("1\t-\tmodel-under-test\tstopped\t2\t$1.00\t1\t1\t5\t-\t-\n"),
        "{status}"
    );
    let swarm = swarm.with("budget_dollars", json!(2.0));
    swarm.continued("agents_ended");
    assert_eq!(swarm.last_end()["spend_dollars"], 1.5);
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    let replaced_inbox = inbox_names(&swarm, 1);
    assert_eq!(replaced_inbox.len(), 1, "{replaced_inbox:?}");
    assert!(
        replaced_inbox[0].ends_with("-result-1.md"),
        "{replaced_inbox:?}"
    );
    assert_eq!(
        swarm.agent_starts(),
        [json!([1, 1]), json!([1, 2]), json!([1, 3])]
    );
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(
        swarm.result("1", 2),
        valid_leg(2, json!(1), json!(2), json!(1), 5.0)
    );
    let status = swarm.status();
    assert!(status.contains("\nspend\t$1.50 / $2.00\n"), "{status}");
    assert!(
        status.ends_with(
            "1\t-\tmodel-under-test\tended: exit 1 after 0 restarts\t3\t$1.50\t2\t2\t5\t-\tnone\n"
        ),
        "{status}"
    );
    swarm.replace(1);
    assert!(!swarm.run.join("agents/1").exists());
    assert!(!swarm.run.join("replaced").exists());
    assert!(swarm.run.join("traces/1.jsonl").exists());
}

#[test]
fn every_part_has_its_own_restarts_and_starts_a_finished_agent_again() {
    let swarm = Swarm::new(&["exit 5", "exit 0"]).allow_restarts();
    swarm.ended("agents_finished");
    swarm.continued("agents_finished");
    let mut ended = exits(&swarm);
    ended.sort_by_key(|exit| exit[0].as_u64());
    assert_eq!(
        ended,
        [
            json!([1, 5, "restart"]),
            json!([1, 5, "restart"]),
            json!([1, 5, "restart"]),
            json!([1, 5, "ended"]),
            json!([1, 5, "restart"]),
            json!([1, 5, "restart"]),
            json!([1, 5, "restart"]),
            json!([1, 5, "ended"]),
            json!([2, 0, "finished"]),
            json!([2, 0, "finished"])
        ]
    );
    let status = swarm.status();
    assert!(
        status.ends_with(
            "1\t-\tmodel-under-test\tended: exit 5 after 3 restarts\t8\t$0.00\t0\t0\t-\t-\tnone\n\
             2\t-\tmodel-under-test\tfinished\t2\t$0.00\t0\t0\t-\t-\t-\n"
        ),
        "{status}"
    );
}

#[test]
fn under_bwrap_a_replaced_session_is_not_mounted() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
ls "$SMENOS_RUN" > seen
exit 1"#])
    .with("sandbox", json!("bwrap"))
    .with("baton", json!("blind"));
    swarm.ended_failed("agents_ended");
    swarm.replace(1);
    assert!(!swarm.run.join("agents/1").exists());
    assert!(!swarm.run.join("replaced").exists());
    swarm.continued("agents_ended");
    assert!(!swarm.run.join("replaced").exists());
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(task.contains(END_FACT), "{task}");
    assert!(!task.contains("You are agent"), "{task}");
    assert!(
        task.contains(
            "\n- A job you leave running in the background is stopped when you reply without a tool call.\n"
        ),
        "{task}"
    );
    assert_eq!(read(&swarm.work(1, "starts")), "start\n");
    assert_eq!(read(&swarm.work(1, "seen")), "agents\nbin\nsubmit\n");
}

#[test]
fn a_continued_run_keeps_what_was_withdrawn_and_can_withdraw_more() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
case "$(wc -l < starts)" in
1) for answer in 5 3 'withdraw 8 [1]'; do echo "$answer" > answer; n=$(submit answer); await judged "$n"; done;;
2) results > listing; echo 'withdraw 4 [2]' > answer; n=$(submit answer); await judged "$n";;
esac
exit 1"#]);
    swarm.ended("agents_ended");
    let first = read(&swarm.run.join("results/1/1.json"));
    swarm.continued("agents_ended");
    assert_eq!(
        swarm.names()[13..],
        [
            "start",
            "agent_start",
            "submission",
            "result",
            "withdrawn",
            "record",
            "agent_exit",
            "end"
        ]
    );
    assert_eq!(read(&swarm.run.join("results/1/1.json")), first);
    assert_eq!(swarm.result("1", 1), withdrawn(1, json!(1), 5.0, 3));
    assert_eq!(swarm.result("1", 2), withdrawn(2, json!(1), 3.0, 4));
    assert_eq!(
        read(&swarm.work(1, "listing")),
        "number\tverdict\tmeasure\trecord\tfeedback\n\
         3\tvalid\t8\t-\t\"ok\"\n\
         2\tvalid\t3\trecord\t\"ok\"\n\
         1\twithdrawn\t5\t-\t\"ok\"\n"
    );
    let numbers = |name: &str| -> Vec<u64> {
        swarm
            .events_named(name)
            .iter()
            .map(|event| event["number"].as_u64().expect("a number"))
            .collect()
    };
    assert_eq!(numbers("record"), [1, 2, 4]);
    assert_eq!(numbers("withdrawn"), [1, 2]);
    assert!(swarm.events_named("record_none").is_empty());
    assert_eq!(read(&swarm.run.join("record/answer")), "withdraw 4 [2]\n");

    let swarm = Swarm::new(&[
        r#"
echo start >> starts
case "$(wc -l < starts)" in
1) for answer in 5 'withdraw 6 [1]'; do echo "$answer" > answer; n=$(submit answer); await judged "$n"; done;;
2) for answer in 7 'withdraw 8 [2]'; do echo "$answer" > answer; n=$(submit answer); await judged "$n"; done;;
esac
exit 1"#,
        "idle",
    ]);
    let part = [
        "start",
        "agent_start",
        "agent_start",
        "submission",
        "result",
        "record",
        "submission",
        "result",
        "withdrawn",
        "record",
        "agent_exit",
    ];
    let child = swarm.spawn();
    wait_for("the first part's work", || {
        swarm.names().len() == part.len()
    });
    signal(&child, "TERM");
    finished(child);
    swarm.wait_end("interrupted");
    assert_eq!(read(&swarm.run.join("record/answer")), "withdraw 6 [1]\n");
    let child = swarm.start("continue");
    wait_for("the second part's work", || {
        swarm.names().len() == 2 * part.len()
    });
    signal(&child, "TERM");
    finished(child);
    wait_for("the end of the part", || {
        swarm.events_named("end").len() == 2
    });
    assert_eq!(swarm.result("1", 1), withdrawn(1, json!(1), 5.0, 2));
    let mut expected_2 = withdrawn(2, json!(1), 6.0, 4);
    expected_2["withdraws"] = json!([1]);
    assert_eq!(swarm.result("1", 2), expected_2);
    assert_eq!(read(&swarm.run.join("record/answer")), "7\n");
    for agent in [1, 2] {
        let names = inbox_names(&swarm, agent);
        let count = |kind: &str| names.iter().filter(|name| name.ends_with(kind)).count();
        assert_eq!(count("-record.md"), 0, "{names:?}");
        assert_eq!(count("-continues.md"), 1, "{names:?}");
    }
}

#[test]
fn judgments_run_concurrently_up_to_judge_concurrency() {
    let swarm = Swarm::new(&[
        "echo 'hold a 5' > answer; submit answer > sub1; idle",
        "await test -e \"$PACKAGE/started-a\"; echo 'hold b 5' > answer; submit answer > sub2; idle",
        "await test -e \"$PACKAGE/started-b\"; echo 'hold c 5' > answer; submit answer > sub3; touch $ROOT/sub3-done; idle",
        "await test -e $ROOT/sub3-done; echo 'hold d 5' > answer; submit answer > sub4; idle",
    ])
    .judge_concurrency(2);
    let mut child = swarm.spawn();
    wait_for("two concurrent judgments", || {
        swarm.package.join("started-a").exists() && swarm.package.join("started-b").exists()
    });
    wait_for("four accepted submissions", || {
        swarm.events_named("submission").len() == 4
    });
    assert!(swarm.run.join("judge/1").exists());
    assert!(swarm.run.join("judge/2").exists());
    assert!(!swarm.run.join("judge/3").exists());
    assert!(!swarm.package.join("started-c").exists());
    assert!(!swarm.run.join("judge/4").exists());
    assert!(!swarm.package.join("started-d").exists());
    std::fs::write(swarm.package.join("open-a"), "").expect("open gate a");
    wait_for("submission 3 to take the freed slot", || {
        swarm.run.join("results/1/1.json").exists() && swarm.package.join("started-c").exists()
    });
    assert!(swarm.run.join("judge/2").exists());
    assert!(swarm.run.join("judge/3").exists());
    assert!(!swarm.run.join("judge/4").exists());
    signal(&child, "TERM");
    assert!(exited(&mut child).signal().is_some());
    for gate in ["open-b", "open-c", "open-d"] {
        std::fs::write(swarm.package.join(gate), "").expect("open gate");
    }
    swarm.wait_end("interrupted");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(
        swarm.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 5.0)
    );
    assert_eq!(
        swarm.result("3", 3),
        valid_leg(3, json!(3), json!(1), json!(1), 5.0)
    );
    assert_eq!(
        swarm.result("4", 4),
        valid_leg(4, json!(4), json!(1), json!(1), 5.0)
    );

    let serial = Swarm::new(&[
        "echo 'hold a 5' > answer; submit answer > sub1; exit 1",
        "await test -e \"$PACKAGE/started-a\"; echo 'hold b 5' > answer; submit answer > sub2; touch $ROOT/sub2-done; exit 1",
        "await test -e $ROOT/sub2-done; echo 'hold c 5' > answer; submit answer > sub3; exit 1",
    ])
    .judge_concurrency(1);
    let child = serial.spawn();
    wait_for("three accepted submissions", || {
        serial.events_named("submission").len() == 3
    });
    assert!(serial.run.join("judge/1").exists());
    assert!(!serial.run.join("judge/2").exists());
    assert!(!serial.package.join("started-b").exists());
    std::fs::write(serial.package.join("open-a"), "").expect("open gate a");
    wait_for("submission 2 to start after submission 1 finishes", || {
        serial.run.join("results/1/1.json").exists() && serial.package.join("started-b").exists()
    });
    assert!(!serial.run.join("judge/3").exists());
    assert!(!serial.package.join("started-c").exists());
    std::fs::write(serial.package.join("open-b"), "").expect("open gate b");
    wait_for("submission 3 to start after submission 2 finishes", || {
        serial.run.join("results/2/2.json").exists() && serial.package.join("started-c").exists()
    });
    std::fs::write(serial.package.join("open-c"), "").expect("open gate c");
    finished(child);
    assert_eq!(serial.end()["reason"], "agents_ended");
    assert_eq!(serial.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(
        serial.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 5.0)
    );
    assert_eq!(
        serial.result("3", 3),
        valid_leg(3, json!(3), json!(1), json!(1), 5.0)
    );
}

#[test]
fn out_of_order_tied_judgments_give_the_record_to_the_lower_submission_number() {
    for direction in ["lower", "higher"] {
        let swarm = Swarm::new(&[
            r#"
echo 'hold a 5' > answer
submit answer > sub1
await test -e $ROOT/done
results > listing
exit 1"#,
            r#"
await test -e "$PACKAGE/started-a"
echo 5 > answer
submit answer > sub2
touch $ROOT/sub2-done
exit 1"#,
        ])
        .judge_direction(direction)
        .judge_concurrency(2);
        let child = swarm.spawn();
        wait_for("submission 2 to finish first and hold the record", || {
            swarm.root.join("sub2-done").exists() && swarm.events_named("record").len() == 1
        });
        assert!(!swarm.run.join("results/1/1.json").exists());
        assert_eq!(swarm.events_named("record")[0]["number"], 2);
        assert_eq!(read(&swarm.run.join("record/answer")), "5\n");
        let mid_status = swarm.status();
        assert!(
            mid_status.contains("\nrecord\tresult 2, agent 2, measure 5\n"),
            "{mid_status}"
        );
        std::fs::write(swarm.package.join("open-a"), "").expect("open gate a");
        wait_for("submission 1 to finish and take the record on tie", || {
            swarm.run.join("results/1/1.json").exists() && swarm.events_named("record").len() == 2
        });
        std::fs::write(swarm.root.join("done"), "").expect("release agent 1");
        finished(child);
        assert_eq!(swarm.end()["reason"], "agents_ended");
        assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
        assert_eq!(
            swarm.result("2", 2),
            valid_leg(2, json!(2), json!(1), json!(1), 5.0)
        );
        let records: Vec<u64> = swarm
            .events_named("record")
            .iter()
            .map(|event| event["number"].as_u64().expect("a number"))
            .collect();
        assert_eq!(records, [2, 1]);
        assert_eq!(read(&swarm.run.join("record/answer")), "hold a 5\n");
        assert_eq!(read(&swarm.work(1, "sub1")), "1\n");
        assert_eq!(read(&swarm.work(2, "sub2")), "1\n");
        assert_eq!(
            read(&swarm.work(1, "listing")),
            "number\tverdict\tmeasure\trecord\tfeedback\n\
             1\tvalid\t5\trecord\t\"ok\"\n"
        );
        let status = swarm.status();
        assert!(
            status.contains("\nrecord\tresult 1, agent 1, measure 5\n"),
            "{status}"
        );
    }
}

#[test]
fn a_judge_usage_limit_ends_the_run_leaves_the_submission_unjudged_and_continue_judges_it() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'limit 5' > answer
  submit answer > sub1
  idle
fi
await judged 1
exit 1"#])
    .enable_judge_limit();
    let line = "judge limit reached: \"try later\"";
    std::fs::write(
        swarm.package.join("judge-limit"),
        format!("earlier stderr line\n  {line}  \n\n"),
    )
    .expect("set the judge limit");
    swarm.ended("judge_usage_limit");
    let end = swarm.end();
    assert_eq!(end["submission"], 1);
    assert_eq!(end["output_last_line"], line);
    assert!(!swarm.run.join("results/1/1.json").exists());
    assert!(swarm.run.join("results/1/1/answer").exists());
    assert!(!swarm.run.join("judge/1").exists());
    let status = swarm.status();
    assert!(
        status.starts_with(&format!("run\tended: judge_usage_limit\t{}\n", json!(line))),
        "{status}"
    );
    assert!(
        status.ends_with("1\t-\tmodel-under-test\tstopped\t1\t$0.00\t0\t0\t-\t-\t-\n"),
        "{status}"
    );
    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear the judge limit");
    swarm.continued("agents_ended");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(read(&swarm.run.join("record/answer")), "limit 5\n");

    let silent = Swarm::new(&["echo 'limit 4' > answer; submit answer; idle"]).enable_judge_limit();
    std::fs::write(silent.package.join("judge-limit"), "  \n\n").expect("set silent limit");
    silent.ended("judge_usage_limit");
    let end = silent.end();
    assert_eq!(end["submission"], 1);
    assert_eq!(end["output_last_line"], "upstream usage limit reached");
    let status = silent.status();
    assert!(
        status.starts_with("run\tended: judge_usage_limit\t\"upstream usage limit reached\"\n"),
        "{status}"
    );
}

#[test]
fn a_judge_usage_limit_on_the_starting_record_refuses_the_run() {
    let swarm = Swarm::new(&["exit 1"])
        .starting_record("limit 9\n")
        .enable_judge_limit();
    std::fs::write(
        swarm.package.join("judge-limit"),
        "judge limit on starting record\n",
    )
    .expect("set the judge limit");
    let error = swarm.refused();
    assert!(
        error.contains("usage limit") && error.contains("judge limit on starting record"),
        "{error}"
    );
    assert!(!swarm.run.join("journal.jsonl").exists());
    assert!(!swarm.run.join("judge/0").exists());

    std::fs::write(swarm.package.join("judge-limit"), "").expect("set empty judge limit");
    let error = swarm.refused();
    assert!(error.contains("usage limit"), "{error}");
    assert!(!swarm.run.join("journal.jsonl").exists());

    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear the judge limit");
    swarm.ended_failed("agents_ended");
    assert_eq!(swarm.result("package", 0), valid(0, Value::Null, 9.0));
}

#[test]
fn a_judge_usage_limit_kills_concurrent_judgments_and_continue_judges_both() {
    let swarm = Swarm::new(&[
        r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'limit 5 started-b' > answer
  submit answer > sub1
  touch $ROOT/sub1-sent
  idle
fi
await judged 1
exit 1"#,
        r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  await test -e $ROOT/sub1-sent
  echo 'hold b 7' > answer
  submit answer > sub2
  idle
fi
await judged 1
exit 1"#,
    ])
    .judge_concurrency(2)
    .enable_judge_limit();
    std::fs::write(swarm.package.join("judge-limit"), "judge limit reached\n")
        .expect("set the judge limit");
    swarm.ended("judge_usage_limit");
    let end = swarm.end();
    assert_eq!(end["submission"], 1);
    assert_eq!(end["output_last_line"], "judge limit reached");
    assert!(!swarm.run.join("judge/1").exists());
    assert!(!swarm.run.join("judge/2").exists());
    assert!(!swarm.run.join("results/1/1.json").exists());
    assert!(!swarm.run.join("results/2/2.json").exists());
    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear the judge limit");
    std::fs::write(swarm.package.join("open-b"), "").expect("open gate b");
    swarm.continued("agents_ended");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    assert_eq!(
        swarm.result("2", 2),
        valid_leg(2, json!(2), json!(1), json!(1), 7.0)
    );
    assert_eq!(
        read(&swarm.run.join("record/answer")),
        "limit 5 started-b\n"
    );
}

#[test]
fn a_judge_usage_limit_during_finish_drain_overrides_the_end_reason() {
    let swarm = Swarm::new(&[r#"
echo start >> starts
if [ "$(wc -l < starts)" -eq 1 ]; then
  echo 'limit 3 release-drain' > answer
  submit answer > sub1
  exit 1
fi
await judged 1
exit 1"#])
    .enable_judge_limit();
    std::fs::write(swarm.package.join("judge-limit"), "limit during drain\n")
        .expect("set the judge limit");
    let child = swarm.spawn();
    wait_for("agent exit and judge start", || {
        !swarm.events_named("agent_exit").is_empty()
            && swarm.run.join("judge/1/submission").exists()
    });
    std::fs::write(swarm.package.join("release-drain"), "").expect("release judge during drain");
    let output = finished(child);
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: judge_usage_limit\n"
    );
    let end = swarm.end();
    assert_eq!(end["reason"], "judge_usage_limit");
    assert_eq!(end["submission"], 1);
    assert_eq!(end["output_last_line"], "limit during drain");
    assert!(!swarm.run.join("results/1/1.json").exists());
    assert!(!swarm.run.join("judge/1").exists());
    std::fs::remove_file(swarm.package.join("judge-limit")).expect("clear the judge limit");
    swarm.continued("agents_ended");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 3.0));
}

#[test]
fn agent_memory_bytes_kills_an_oversized_child_while_the_agent_and_supervisor_survive() {
    let limit = 64 * 1024 * 1024_u64;
    let swarm = Swarm::new(&[r#"
python3 -c 'b = bytearray(128 * 1024 * 1024); b[0::4096] = b"x" * 32768'
echo "$?" > alloc_exit
echo 5 > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .with("agent_memory_bytes", json!(limit));
    swarm.ended("agents_ended");
    assert_eq!(read(&swarm.work(1, "alloc_exit")), "137\n");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.ends_with(&format!(
            "- The machine has {} CPUs.\n\
             - Each agent is limited to 64 MiB of memory ({limit} bytes); a process that exceeds it is killed.\n",
            cpus()
        )),
        "{task}"
    );
    let config = read(&swarm.run.join("agents/1/config.json"));
    assert!(!config.contains("agent_memory_bytes"), "{config}");
}

#[test]
fn under_bwrap_agent_memory_bytes_enforces_the_limit_without_leaking_host_env() {
    let limit = 64 * 1024 * 1024_u64;
    let swarm = Swarm::new(&[r#"
env > env_raw
python3 -c 'b = bytearray(128 * 1024 * 1024); b[0::4096] = b"x" * 32768'
echo "$?" > alloc_exit
echo 5 > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .with("sandbox", json!("bwrap"))
    .with("agent_memory_bytes", json!(limit));
    swarm.config_write();
    let output = finished(
        swarm
            .command("run")
            .env("HOST_SECRET", "do-not-leak")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start swarm"),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: agents_ended\n"
    );
    assert_eq!(read(&swarm.work(1, "alloc_exit")), "137\n");
    assert_eq!(swarm.result("1", 1), valid(1, json!(1), 5.0));
    let env_raw = read(&swarm.work(1, "env_raw"));
    let allowed = [
        "HOME",
        "OLDPWD",
        "PACKAGE",
        "PATH",
        "PWD",
        "SHLVL",
        "SMENOS_AGENT",
        "SMENOS_BATON",
        "SMENOS_RUN",
        "_",
    ];
    let mut seen = Vec::new();
    for line in env_raw.lines() {
        let Some((key, value)) = line.split_once('=') else {
            panic!("unexpected env line: {line}");
        };
        assert!(allowed.contains(&key), "leaked host env var: {line}");
        seen.push((key, value));
    }
    assert!(
        !env_raw.contains("XDG_RUNTIME_DIR")
            && !env_raw.contains("DBUS_SESSION_BUS_ADDRESS")
            && !env_raw.contains("HOST_SECRET"),
        "{env_raw}"
    );
    assert!(
        seen.contains(&("PACKAGE", "/package")),
        "missing PACKAGE in {env_raw}"
    );
    assert!(
        seen.contains(&("SMENOS_AGENT", "1")),
        "missing SMENOS_AGENT in {env_raw}"
    );
    let run_str = swarm.run.display().to_string();
    assert!(
        seen.contains(&("SMENOS_RUN", run_str.as_str())),
        "missing SMENOS_RUN in {env_raw}"
    );
    let home_str = swarm.run.join("agents/1/home").display().to_string();
    assert!(
        seen.contains(&("HOME", home_str.as_str())),
        "missing HOME in {env_raw}"
    );
    let task = read(&swarm.run.join("agents/1/task.md"));
    assert!(
        task.ends_with(&format!(
            "- The machine has {} CPUs.\n\
             - Each agent is limited to 64 MiB of memory ({limit} bytes); a process that exceeds it is killed.\n",
            cpus()
        )),
        "{task}"
    );
}

#[test]
fn agent_memory_bytes_finds_the_user_bus_without_xdg_runtime_dir() {
    let limit = 64 * 1024 * 1024_u64;
    let swarm = Swarm::new(&[r#"
env > env_raw
python3 -c 'b = bytearray(128 * 1024 * 1024); b[0::4096] = b"x" * 32768'
echo "$?" > alloc_exit
exit 1"#])
    .with("sandbox", json!("bwrap"))
    .with("agent_memory_bytes", json!(limit));
    swarm.config_write();
    let output = finished(
        swarm
            .command("run")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start swarm"),
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "smenos: the run ended: agents_ended\n"
    );
    assert_eq!(read(&swarm.work(1, "alloc_exit")), "137\n");
    let env_raw = read(&swarm.work(1, "env_raw"));
    assert!(!env_raw.contains("XDG_RUNTIME_DIR"), "{env_raw}");
    assert!(!env_raw.contains("DBUS_SESSION_BUS_ADDRESS"), "{env_raw}");
}

#[test]
fn agent_memory_bytes_refuses_before_starting_when_user_systemd_is_unavailable() {
    let swarm = Swarm::new(&["exit 1"]).with("agent_memory_bytes", json!(64 * 1024 * 1024));
    swarm.config_write();
    let output = swarm
        .command("run")
        .env("XDG_RUNTIME_DIR", swarm.root.join("no-runtime-dir"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .stdin(Stdio::null())
        .output()
        .expect("run swarm");
    assert_eq!(output.status.code(), Some(1));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("systemd-run --user --scope"), "{error}");
    assert!(
        error.contains("fix user systemd or adjust the resource limit"),
        "{error}"
    );
    assert!(!swarm.run.join("agents").exists());
    assert!(!swarm.run.join("journal.jsonl").exists());
}
