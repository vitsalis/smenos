use super::*;

#[test]
fn a_task_takes_two_bash_calls_and_a_reply() {
    let reasoning = reasoning();
    let first = call("c1", "echo one > note");
    let second = call("c2", "cat note; echo two >&2; exit 3");
    let run = Run::start(vec![
        stream(&[reasoning.clone(), first.clone()]),
        stream(std::slice::from_ref(&second)),
        stream(&[message("Two files.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.result(), "Two files.");
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].json()["prompt_cache_key"],
        requests[2].json()["prompt_cache_key"]
    );
    let inputs = run.inputs();
    assert_eq!(inputs[0], vec![user(TASK)]);
    let input = &inputs[2];
    assert_eq!(input.len(), 6);
    assert_eq!(input[0], user(TASK));
    assert_eq!(input[1], sent(reasoning));
    assert_eq!(input[2], sent(first));
    assert_eq!(input[3]["call_id"], "c1");
    assert!(output(&input[3]).starts_with("[exit 0, "));
    assert!(output(&input[3]).ends_with(" s]"));
    assert_eq!(input[4], sent(second));
    assert_eq!(input[5]["call_id"], "c2");
    assert!(output(&input[5]).starts_with("one\ntwo\n[exit 3, "));
    let transcript = run.transcript();
    assert_eq!(transcript[..6], input[..]);
    assert_eq!(transcript[6], sent(message("Two files.")));
    assert_eq!(transcript.len(), 7);
    assert_eq!(
        run.events(),
        ["model", "tool", "model", "tool", "model", "end"]
    );
    let journal = run.journal();
    assert_eq!(journal[0]["input_tokens"], 100);
    assert_eq!(journal[0]["cached_input_tokens"], 40);
    assert_eq!(journal[0]["output_tokens"], 10);
    assert!(journal[0]["seconds"].is_f64());
    assert_eq!(journal[3]["command"], "cat note; echo two >&2; exit 3");
    assert_eq!(journal[3]["exit"], 3);
    assert_eq!(journal[5]["reason"], "reply");
}

#[test]
fn the_request_has_the_required_fields_and_no_forbidden_ones() {
    let run = Run::start(vec![stream(&[message("Done.")])]);
    run.run_to_reply();
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/responses");
    assert_eq!(requests[0].header("authorization"), "Bearer access-current");
    let body = requests[0].json();
    assert_eq!(body["prompt_cache_key"], requests[0].header("session_id"));
    assert_eq!(body["model"], "model-under-test");
    assert_eq!(body["instructions"], PROMPT);
    assert_eq!(body["input"], json!([user(TASK)]));
    assert_eq!(body["reasoning"], json!({ "effort": "high" }));
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["parallel_tool_calls"], false);
    assert!(
        !body["prompt_cache_key"]
            .as_str()
            .expect("a cache key")
            .is_empty()
    );
    let tools = body["tools"].as_array().expect("the tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["name"], "bash");
    assert!(
        tools[0]["description"]
            .as_str()
            .expect("a description")
            .contains("> job.log 2>&1 &")
    );
    assert_eq!(
        tools[0]["parameters"]["properties"]["command"]["type"],
        "string"
    );
    assert_eq!(
        tools[0]["parameters"]["properties"]["timeout_seconds"]["type"],
        "integer"
    );
    assert_eq!(tools[0]["parameters"]["required"], json!(["command"]));
    for forbidden in [
        "previous_response_id",
        "max_output_tokens",
        "temperature",
        "metadata",
    ] {
        assert!(
            body.get(forbidden).is_none(),
            "the request carries {forbidden}"
        );
    }
}

#[cfg(target_os = "linux")]
#[track_caller]
fn assert_killed_promptly(run: &Run, command: &mut Command, prefix: &str) -> Vec<Vec<Value>> {
    let output_result = wait_for_exit(command, Duration::from_secs(15));
    assert!(
        output_result.status.success(),
        "the agent under bwrap failed: {}",
        String::from_utf8_lossy(&output_result.stderr)
    );
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert!(
        output(&inputs[1][2]).starts_with(&format!("{prefix}\n[killed after ")),
        "{}",
        output(&inputs[1][2])
    );
    assert!(output(&inputs[1][2]).ends_with(" s]"));
    let journal = run.journal();
    assert_eq!(journal[1]["killed"], true);
    assert_eq!(journal[1]["exit"], Value::Null);
    let seconds = journal[1]["seconds"].as_f64().expect("elapsed seconds");
    assert!(seconds < 10.0, "command took {seconds}s to be killed");
    inputs
}

#[cfg(target_os = "linux")]
fn bwrap_agent_without_kill(run: &Run) -> Command {
    let mut masked = std::collections::BTreeSet::new();
    for candidate in [PathBuf::from("/bin/kill"), PathBuf::from("/usr/bin/kill")] {
        if let Ok(real) = std::fs::canonicalize(&candidate) {
            masked.insert(real);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if let Ok(real) = std::fs::canonicalize(dir.join("kill")) {
                masked.insert(real);
            }
        }
    }
    let dev_null = Path::new("/dev/null");
    let binds: Vec<(&Path, &Path)> = masked
        .iter()
        .map(|path| (dev_null, path.as_path()))
        .collect();
    bwrap_agent_with_ro_binds(run, &binds)
}

#[cfg(target_os = "linux")]
#[test]
fn a_command_is_killed_at_its_timeout_inside_bwrap_pid_namespace() {
    let run = Run::start(vec![
        stream(&[call_arguments(
            "c1",
            json!({
                "command": "echo $$ > shell_pid; sh -c 'sleep 60; true' & echo $! > child_pid; echo begun; wait",
                "timeout_seconds": 1
            }),
        )]),
        stream(&[call_arguments(
            "c2",
            json!({
                "command": "pid=$(cat child_pid); until [ ! -d \"/proc/$pid\" ]; do sleep 0.01; done; echo gone",
                "timeout_seconds": 5
            }),
        )]),
        stream(&[message("Done.")]),
    ]);
    let inputs = assert_killed_promptly(&run, &mut bwrap_agent(&run), "begun");
    let shell_pid: u32 = std::fs::read_to_string(run.workdir.join("shell_pid"))
        .expect("read shell pid")
        .trim()
        .parse()
        .expect("numeric shell pid");
    assert!(
        (2..=64).contains(&shell_pid),
        "expected low pid inside bwrap pid namespace, got {shell_pid}"
    );
    assert!(output(&inputs[2][4]).starts_with("gone\n[exit 0, "));
}

#[cfg(target_os = "linux")]
#[test]
fn a_timed_out_command_survives_poisoned_env_and_setpgid_escape() {
    let escape = r#"exec python3 -c 'import os, time
r1, w1 = os.pipe()
pg_child = os.fork()
if pg_child == 0:
    os.close(r1)
    os.write(w1, str(os.getpid()).encode() + b"\n")
    os.close(w1)
    time.sleep(60)
os.close(w1)
with open("pg_child_pid", "wb") as f:
    f.write(os.read(r1, 64))
os.close(r1)
r2, w2 = os.pipe()
p = os.fork()
if p == 0:
    os.close(r2)
    os.setpgid(0, 0)
    os.write(w2, b"x")
    os.close(w2)
    time.sleep(60)
os.close(w2)
os.read(r2, 1)
os.close(r2)
os.setpgid(0, p)
print("escaped", flush=True)
time.sleep(60)'"#;
    let check_pg = r#"python3 -c 'import os, sys, time
pid = open("pg_child_pid").read().strip()
deadline = time.monotonic() + 2.0
while os.path.exists(f"/proc/{pid}") and time.monotonic() < deadline:
    time.sleep(0.01)
if os.path.exists(f"/proc/{pid}"):
    print("pg-alive")
    sys.exit(1)
print("pg-gone")'"#;
    let run = Run::start(vec![
        stream(&[call_arguments(
            "c1",
            json!({ "command": escape, "timeout_seconds": 1 }),
        )]),
        stream(&[call_arguments(
            "c2",
            json!({ "command": check_pg, "timeout_seconds": 5 }),
        )]),
        stream(&[message("Done.")]),
    ]);
    let mut command = bwrap_agent_without_kill(&run);
    command.env("BASH_FUNC_builtin%%", "() { :; }");
    let inputs = assert_killed_promptly(&run, &mut command, "escaped");
    assert!(
        output(&inputs[2][4]).starts_with("pg-gone\n[exit 0, "),
        "{}",
        output(&inputs[2][4])
    );
}

fn cut_line(run: &Run, left_out: u64, name: &str) -> String {
    format!(
        "\n[agent] {left_out} bytes of output left out here: the limit is 64; the whole output is in {}\n",
        run.session
            .canonicalize()
            .expect("resolve the session")
            .join("outputs")
            .join(name)
            .display()
    )
}

fn kept_outputs(run: &Run) -> Vec<String> {
    dir_file_names(&run.session.join("outputs"))
}

#[test]
fn a_long_output_is_cut_in_the_middle_and_kept_whole_in_a_file() {
    let run = Run::start(vec![
        stream(&[call(
            "c1",
            "printf 'a%.0s' $(seq 100); printf '\\377'; printf 'b%.0s' $(seq 100)",
        )]),
        stream(&[call(
            "c2",
            "tail -c +33 \"$SMENOS_SESSION/outputs/1-1\" | head -c 8",
        )]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let input = &run.inputs()[2];
    let expected = format!(
        "{}{}{}\n[exit 0, ",
        "a".repeat(32),
        cut_line(&run, 137, "1-1"),
        "b".repeat(32)
    );
    assert!(
        output(&input[2]).starts_with(&expected),
        "{}",
        output(&input[2])
    );
    assert!(output(&input[4]).starts_with("aaaaaaaa\n[exit 0, "));
    let mut whole = vec![b'a'; 100];
    whole.push(0xff);
    whole.extend([b'b'; 100]);
    assert_eq!(
        std::fs::read(run.session.join("outputs/1-1")).expect("read the kept output"),
        whole
    );
    assert_eq!(kept_outputs(&run), ["1-1"]);
}

#[test]
fn an_output_within_the_limit_leaves_no_file() {
    let run = Run::start(vec![
        stream(&[call("c1", "printf 'a%.0s' $(seq 64)")]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let input = &run.inputs()[1];
    assert!(output(&input[2]).starts_with(&format!("{}\n[exit 0, ", "a".repeat(64))));
    assert!(kept_outputs(&run).is_empty());
    assert!(!run.session.join("state/output").exists());
}

#[test]
fn cut_outputs_of_one_reply_of_later_turns_and_after_a_resume_are_all_kept() {
    let long = |letter: &str| format!("printf '{letter}%.0s' $(seq 100)");
    let run = Run::start(vec![
        stream(&[call("c1", &long("a")), call("c2", &long("b"))]),
        stream(&[call("c3", "true"), call("c4", &long("c"))]),
        stream(&[call("c5", WAITING_COMMAND)]),
        stream(&[call("c6", &long("d"))]),
        stream(&[message("Done.")]),
    ]);
    run.kill_during_command();
    assert_eq!(kept_outputs(&run), ["1-1", "1-2", "2-2"]);
    run.run_to_reply();
    assert_eq!(kept_outputs(&run), ["1-1", "1-2", "2-2", "4-1"]);
    for (name, letter) in [("1-1", "a"), ("1-2", "b"), ("2-2", "c"), ("4-1", "d")] {
        assert_eq!(
            std::fs::read_to_string(run.session.join("outputs").join(name))
                .expect("read a kept output"),
            letter.repeat(100)
        );
    }
    let transcript = run.transcript();
    let outputs: Vec<&str> = transcript
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .map(output)
        .collect();
    assert!(outputs[0].contains(&cut_line(&run, 36, "1-1")));
    assert!(outputs[1].contains(&cut_line(&run, 36, "1-2")));
    assert!(outputs[3].contains(&cut_line(&run, 36, "2-2")));
    assert!(outputs[5].contains(&cut_line(&run, 36, "4-1")));
}

#[test]
fn a_timeout_outside_the_configured_range_is_rejected_without_running_bash() {
    let run = Run::start(vec![
        stream(&[call_arguments(
            "c1",
            json!({ "command": "touch ran", "timeout_seconds": 0 }),
        )]),
        stream(&[call_arguments(
            "c2",
            json!({ "command": "touch ran", "timeout_seconds": 61 }),
        )]),
        stream(&[call_arguments(
            "c3",
            json!({ "command": "echo ok", "timeout_seconds": 60 }),
        )]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 4);
    let input = &inputs[3];
    assert_eq!(input[2]["call_id"], "c1");
    assert_eq!(
        output(&input[2]),
        "[agent] timeout_seconds is 0; give an integer from 1 to 60"
    );
    assert_eq!(input[4]["call_id"], "c2");
    assert_eq!(
        output(&input[4]),
        "[agent] timeout_seconds is 61; give an integer from 1 to 60"
    );
    assert_eq!(input[6]["call_id"], "c3");
    assert!(output(&input[6]).starts_with("ok\n[exit 0, "));
    assert!(!run.workdir.join("ran").exists());
    assert_eq!(
        run.events(),
        ["model", "model", "model", "tool", "model", "end"]
    );
}

#[test]
fn an_invalid_bash_timeout_configuration_is_rejected() {
    for (timeout, timeout_max, expected) in [
        (
            0,
            60,
            "agent: bash_timeout_seconds is 0; give seconds above zero\n",
        ),
        (
            30,
            29,
            "agent: bash_timeout_seconds_max is 29, below bash_timeout_seconds (30); give at least 30\n",
        ),
    ] {
        let run = Run::start(Vec::new());
        run.config_set("bash_timeout_seconds", json!(timeout));
        run.config_set("bash_timeout_seconds_max", json!(timeout_max));
        let output = run.run();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(String::from_utf8_lossy(&output.stderr), expected);
        assert!(run.fake.requests().is_empty());
        assert!(!run.session.join("journal.jsonl").exists());
    }
}

#[test]
fn a_call_that_is_not_a_bash_command_is_answered_with_the_reason() {
    let mut unknown = call("c2", "true");
    unknown["name"] = json!("python");
    let run = Run::start(vec![
        stream(&[call_arguments("c1", json!({ "cmd": "true" }))]),
        stream(&[unknown]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let input = &run.inputs()[2];
    assert!(output(&input[2]).starts_with("[agent] the arguments were not accepted: "));
    assert_eq!(
        output(&input[4]),
        "[agent] there is no tool \"python\"; the only tool is bash"
    );
}

#[test]
fn a_command_with_a_nul_byte_is_rejected_without_crashing() {
    let run = Run::start(vec![
        stream(&[call("c1", "echo before\0after")]),
        stream(&[call("c2", "echo ok")]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 3);
    let input = &inputs[2];
    assert_eq!(input[2]["call_id"], "c1");
    assert_eq!(
        output(&input[2]),
        "[agent] the command contains a NUL byte; remove it and try again"
    );
    assert_eq!(input[4]["call_id"], "c2");
    assert!(output(&input[4]).starts_with("ok\n[exit 0, "));
    assert_eq!(run.events(), ["model", "model", "tool", "model", "end"]);
}

#[test]
fn an_inbox_file_becomes_a_user_message() {
    let run = Run::start(vec![
        stream(&[call("c1", "echo third > \"$SMENOS_SESSION/inbox/c.md\"")]),
        stream(&[message("Done.")]),
    ]);
    let inbox = run.session.join("inbox");
    std::fs::create_dir(&inbox).expect("create the inbox");
    std::fs::write(inbox.join("b.md"), "second").expect("write an inbox file");
    std::fs::write(inbox.join("a.md"), "first").expect("write an inbox file");
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs[0], vec![user(TASK), user("first"), user("second")]);
    assert_eq!(inputs[1].len(), 6);
    assert_eq!(inputs[1][5], user("third\n"));
    assert_eq!(
        std::fs::read_dir(&inbox).expect("list the inbox").count(),
        0
    );
}

#[test]
fn inbox_ignores_atomic_write_temp_files() {
    let run = Run::start(vec![
        stream(&[call("c1", "printf 'step1\\n'")]),
        stream(&[message("All good.")]),
    ]);
    std::fs::create_dir_all(run.session.join("inbox")).expect("create inbox");
    std::fs::write(
        run.session.join("inbox/.smenos-tmp-99999-0"),
        "partial abandoned atomic write",
    )
    .expect("write abandoned atomic temp");
    std::fs::write(
        run.session.join("inbox/1-leg_cap_warning.md"),
        "Real notice.",
    )
    .expect("write real notice");
    run.run_to_reply();
    assert_eq!(run.result(), "All good.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0], vec![user(TASK), user("Real notice.")]);
    assert!(
        !run.session.join("inbox/1-leg_cap_warning.md").exists(),
        "delivered notice must be removed"
    );
    assert!(
        run.session.join("inbox/.smenos-tmp-99999-0").exists(),
        "internal atomic-write staging file must be skipped by agent inbox delivery"
    );
}

#[test]
fn inbox_claim_reconciles_crash_between_transcript_save_and_inbox_unlink() {
    let warning = "This leg has used 86% of its context window and resets at 100%, wiping your working directory; submit any verified work now with `submit <file>...`.\n";
    let warning_sha256: String = agent::sha256(warning.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let claim = json!({
        "committed_items_len": 2,
        "entries": [{
            "name": "1-leg_cap_warning.md",
            "sha256": warning_sha256,
        }],
    })
    .to_string();

    let committed = Run::start(vec![stream(&[message("Single warning delivered.")])]);
    std::fs::create_dir_all(committed.session.join("inbox")).expect("create inbox");
    std::fs::create_dir_all(committed.session.join("state")).expect("create state");
    let seeded_transcript = json!({
        "items": [user(TASK), user(warning)]
    });
    std::fs::write(
        committed.session.join("transcript.json"),
        seeded_transcript.to_string(),
    )
    .expect("write committed transcript");
    std::fs::write(
        committed.session.join("inbox/1-leg_cap_warning.md"),
        warning,
    )
    .expect("leave un-unlinked warning file");
    std::fs::write(
        committed.session.join("inbox/2-continues.md"),
        "The run continues.\n",
    )
    .expect("write subsequent continue notice");
    std::fs::write(committed.session.join("state/inbox_claim.json"), &claim)
        .expect("write committed inbox claim");

    committed.run_to_reply();
    assert_eq!(committed.result(), "Single warning delivered.");
    let committed_inputs = committed.inputs();
    assert_eq!(committed_inputs.len(), 1);
    assert_eq!(
        committed_inputs[0],
        vec![user(TASK), user(warning), user("The run continues.\n")],
        "already-persisted warning must not be duplicated on restart"
    );
    assert!(
        !committed
            .session
            .join("inbox/1-leg_cap_warning.md")
            .exists()
    );
    assert!(!committed.session.join("state/inbox_claim.json").exists());

    let uncommitted = Run::start(vec![stream(&[message("Delivered after pre-save crash.")])]);
    std::fs::create_dir_all(uncommitted.session.join("inbox")).expect("create inbox");
    std::fs::create_dir_all(uncommitted.session.join("state")).expect("create state");
    let pre_transcript = json!({
        "items": [user(TASK)]
    });
    std::fs::write(
        uncommitted.session.join("transcript.json"),
        pre_transcript.to_string(),
    )
    .expect("write pre-crash transcript");
    std::fs::write(
        uncommitted.session.join("inbox/1-leg_cap_warning.md"),
        warning,
    )
    .expect("write warning file");
    std::fs::write(uncommitted.session.join("state/inbox_claim.json"), &claim)
        .expect("write uncommitted inbox claim");

    uncommitted.run_to_reply();
    assert_eq!(uncommitted.result(), "Delivered after pre-save crash.");
    let uncommitted_inputs = uncommitted.inputs();
    assert_eq!(uncommitted_inputs.len(), 1);
    assert_eq!(uncommitted_inputs[0], vec![user(TASK), user(warning)]);
    assert!(
        !uncommitted
            .session
            .join("inbox/1-leg_cap_warning.md")
            .exists()
    );
    assert!(!uncommitted.session.join("state/inbox_claim.json").exists());
}

#[test]
fn inbox_claim_rejects_path_traversal_and_preserves_outside_files() {
    let victim_rel = "victim_rel.txt";
    let victim_abs = "victim_abs.txt";
    for (entry_name, sha256) in [
        (format!("../{victim_rel}"), Value::Null),
        (
            format!("../{victim_rel}"),
            json!("3c363836cf4e16666669a25da280a1865c2d2874b68c08370c324a030259f756"),
        ),
        (format!("../../work/{victim_rel}"), Value::Null),
        ("sub/nested.md".to_owned(), Value::Null),
        ("..".to_owned(), Value::Null),
    ] {
        let run = Run::start(vec![stream(&[message("Should not run.")])]);
        std::fs::create_dir_all(run.session.join("inbox")).expect("create inbox");
        std::fs::create_dir_all(run.session.join("state")).expect("create state");
        let outside = run.session.join(victim_rel);
        let work_outside = run.workdir.join(victim_rel);
        std::fs::write(&outside, "precious").expect("write session outside file");
        std::fs::write(&work_outside, "precious work").expect("write work outside file");
        let transcript = json!({ "items": [user(TASK), user("claimed")] });
        std::fs::write(run.session.join("transcript.json"), transcript.to_string())
            .expect("write transcript");
        let claim = json!({
            "committed_items_len": 2,
            "entries": [{ "name": entry_name, "sha256": sha256 }],
        });
        std::fs::write(
            run.session.join("state/inbox_claim.json"),
            claim.to_string(),
        )
        .expect("write malicious claim");
        let out = run.run();
        assert_eq!(out.status.code(), Some(1), "entry {entry_name:?} must fail");
        assert!(outside.exists(), "outside file must not be deleted");
        assert!(
            work_outside.exists(),
            "work outside file must not be deleted"
        );
        assert!(run.fake.requests().is_empty());
    }

    let abs_run = Run::start(vec![stream(&[message("Should not run.")])]);
    std::fs::create_dir_all(abs_run.session.join("inbox")).expect("create inbox");
    std::fs::create_dir_all(abs_run.session.join("state")).expect("create state");
    let abs_victim = abs_run.root.join(victim_abs);
    std::fs::write(&abs_victim, "precious abs").expect("write abs victim");
    let transcript = json!({ "items": [user(TASK), user("claimed")] });
    std::fs::write(
        abs_run.session.join("transcript.json"),
        transcript.to_string(),
    )
    .expect("write transcript");
    let claim = json!({
        "committed_items_len": 2,
        "entries": [{ "name": abs_victim.to_string_lossy(), "sha256": Value::Null }],
    });
    std::fs::write(
        abs_run.session.join("state/inbox_claim.json"),
        claim.to_string(),
    )
    .expect("write abs claim");
    let out = abs_run.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(abs_victim.exists(), "absolute victim must not be deleted");
    assert!(abs_run.fake.requests().is_empty());

    let sym_run = Run::start(vec![stream(&[message("Symlink preserved.")])]);
    std::fs::create_dir_all(sym_run.session.join("inbox")).expect("create inbox");
    std::fs::create_dir_all(sym_run.session.join("state")).expect("create state");
    let sym_target = sym_run.root.join("sym_target.txt");
    std::fs::write(&sym_target, "keep").expect("write target");
    let sym_path = sym_run.session.join("inbox/link.md");
    std::os::unix::fs::symlink(&sym_target, &sym_path).expect("create symlink");
    let transcript = json!({ "items": [user(TASK), user("claimed")] });
    std::fs::write(
        sym_run.session.join("transcript.json"),
        transcript.to_string(),
    )
    .expect("write transcript");
    let claim = json!({
        "committed_items_len": 2,
        "entries": [{ "name": "link.md", "sha256": Value::Null }],
    });
    std::fs::write(
        sym_run.session.join("state/inbox_claim.json"),
        claim.to_string(),
    )
    .expect("write symlink claim");
    sym_run.run_to_reply();
    assert!(
        std::fs::symlink_metadata(&sym_path).is_ok(),
        "symlink inside inbox must not be unlinked when sha256 is null"
    );
    assert!(sym_target.exists());
}

#[test]
fn bash_timeout_overflow_does_not_panic_or_leak_command() {
    let run = Run::start(vec![
        stream(&[call("c1", "printf 'huge-timeout-ok\\n'")]),
        stream(&[message("Done.")]),
    ]);
    run.config_set("bash_timeout_seconds", json!(u64::MAX));
    run.config_set("bash_timeout_seconds_max", json!(u64::MAX));
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert!(output(&inputs[1][2]).starts_with("huge-timeout-ok\n[exit 0, "));
}

#[test]
fn bash_runs_non_login_preserving_path_and_reaps_background_pgids_on_session_exit() {
    let run = Run::start(vec![
        stream(&[call(
            "c1",
            "custom_helper_bin > helper.out; nohup sh -c 'mkfifo bg.fifo; echo $$ > bg.pid; exec 3<>bg.fifo; read _ <&3' >/dev/null 2>&1 & until [ -s bg.pid ]; do :; done; cat bg.pid",
        )]),
        stream(&[call(
            "c2",
            "kill -0 \"$(cat bg.pid)\" && echo still-running",
        )]),
        stream(&[message("Done.")]),
    ]);
    let home = run.root.join("home");
    for profile in [".bash_profile", ".profile"] {
        std::fs::write(
            home.join(profile),
            "export PATH=/usr/bin:/bin\ntouch \"$HOME/login_sourced\"\n",
        )
        .expect("write login profile");
    }
    let custom_bin = run.root.join("custom-bin");
    std::fs::create_dir_all(&custom_bin).expect("create custom bin");
    let helper = custom_bin.join("custom_helper_bin");
    std::fs::write(&helper, "#!/bin/sh\nprintf 'helper-ok\\n'\n").expect("write helper");
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755))
        .expect("chmod helper");
    let mut paths = vec![custom_bin];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").expect("PATH"),
    ));
    let joined_path = std::env::join_paths(paths).expect("join PATH");
    let mut cmd = run.agent();
    cmd.env("PATH", joined_path);
    let out = cmd.output().expect("run agent");
    assert!(
        out.status.success(),
        "agent failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(run.result(), "Done.");
    assert!(
        !home.join("login_sourced").exists(),
        "bash tool must not source login profiles that overwrite PATH"
    );
    assert_eq!(
        std::fs::read_to_string(run.workdir.join("helper.out")).expect("read helper.out"),
        "helper-ok\n"
    );
    let inputs = run.inputs();
    assert!(
        output(&inputs[2][4]).starts_with("still-running\n[exit 0, "),
        "detached job should stay alive across tool calls within a session run: {}",
        output(&inputs[2][4])
    );
    let bg_pid = std::fs::read_to_string(run.workdir.join("bg.pid"))
        .expect("read bg.pid")
        .trim()
        .to_owned();
    wait_for(
        "detached background pgid to be reaped on session exit",
        || !crate::fake::pid_is_alive(&bg_pid),
    );
}

#[test]
fn bash_timeout_kills_stopped_process_group_without_hanging() {
    let run = Run::start(vec![
        stream(&[call_arguments(
            "c_stop",
            json!({ "command": "kill -STOP 0", "timeout_seconds": 1 }),
        )]),
        stream(&[message("Recovered after SIGSTOP timeout.")]),
    ]);
    let started = std::time::Instant::now();
    let out = run.agent().output().expect("run agent with kill -STOP 0");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "kill -STOP 0 defeated bash tool timeout: {:?}",
        started.elapsed()
    );
    assert!(
        out.status.success(),
        "agent failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(run.result(), "Recovered after SIGSTOP timeout.");
    let inputs = run.inputs();
    let tool_out = output(&inputs[1][2]);
    assert!(
        tool_out.contains("[killed after "),
        "expected killed-after marker after kill -STOP 0: {tool_out}"
    );
}
