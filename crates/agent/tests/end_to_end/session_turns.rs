use super::*;

#[test]
fn bash_edits_to_transcript_are_overwritten_and_turns_append_no_meter() {
    let first = call(
        "c1",
        "echo one > note; cp edited.json \"$SMENOS_SESSION/transcript.json\"",
    );
    let second = call(
        "c2",
        "echo nonsense > \"$SMENOS_SESSION/transcript.json\"; cat note",
    );
    let run = Run::start(vec![
        stream(std::slice::from_ref(&first)),
        stream(std::slice::from_ref(&second)),
        stream(&[message("Done.")]),
    ]);
    let edited = json!({ "items": [user("A shorter task.")] });
    std::fs::write(run.workdir.join("edited.json"), edited.to_string()).expect("write the edit");
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 3);
    assert_eq!(inputs[0], vec![user(TASK)]);
    for request_input in &inputs {
        for item in request_input {
            if item["role"] == "user" {
                assert!(
                    !text(item).starts_with("[agent] turn "),
                    "unexpected meter message: {item}"
                );
            }
        }
    }
    assert_eq!(inputs[1].len(), 3);
    assert_eq!(inputs[1][0], user(TASK));
    assert_eq!(inputs[1][1], sent(first));
    assert_eq!(inputs[1][2]["call_id"], "c1");
    assert!(output(&inputs[1][2]).starts_with("[exit 0, "));
    assert_eq!(inputs[2].len(), 5);
    assert_eq!(inputs[2][..3], inputs[1][..]);
    assert_eq!(inputs[2][3], sent(second));
    assert_eq!(inputs[2][4]["call_id"], "c2");
    assert!(output(&inputs[2][4]).starts_with("one\n[exit 0, "));
    assert_eq!(
        run.events(),
        ["model", "tool", "model", "tool", "model", "end"]
    );
    assert!(!run.session.join("state/accepted.json").exists());
    let transcript = run.transcript();
    assert_eq!(transcript.len(), 6);
    assert_eq!(transcript[..5], inputs[2][..]);
    assert_eq!(transcript[5], sent(message("Done.")));
    let state: Value = serde_json::from_slice(
        &std::fs::read(run.session.join("state/state.json")).expect("read state"),
    )
    .expect("state json");
    assert_eq!(state["turns"], 3);
    assert_eq!(state["input_tokens"], 300);
    assert_eq!(state["cached_input_tokens"], 120);
    assert_eq!(state["output_tokens"], 30);
    assert!(state.get("transcript_sha256").is_none());
}

#[test]
fn a_prepopulated_transcript_is_loaded_and_resumed_without_edit_notices() {
    let run = Run::start(vec![
        stream(&[message("First reply.")]),
        stream(&[message("Second reply.")]),
    ]);
    let seeded = json!({ "items": [user("Seeded task.")] });
    std::fs::write(run.session.join("transcript.json"), seeded.to_string())
        .expect("write seeded transcript");
    run.run_to_reply();
    assert_eq!(run.result(), "First reply.");
    assert!(!run.session.join("state/accepted.json").exists());
    assert_eq!(
        run.transcript(),
        vec![user("Seeded task."), sent(message("First reply."))]
    );
    std::fs::write(run.session.join("inbox/next.md"), "Follow up.").expect("write inbox");
    run.run_to_reply();
    assert_eq!(run.result(), "Second reply.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0], vec![user("Seeded task.")]);
    assert_eq!(
        inputs[1],
        vec![
            user("Seeded task."),
            sent(message("First reply.")),
            user("Follow up."),
        ]
    );
    assert_eq!(run.events(), ["model", "end", "model", "end"]);
}

#[test]
fn a_request_rejected_inside_the_stream_without_an_edit_ends_the_run() {
    for event in [
        json!({ "type": "error", "error": { "message": "the input is wrong", "type": "invalid_request_error" } }),
        json!({ "type": "response.failed", "response": { "error": {
            "message": "the input is wrong",
            "type": "invalid_request_error",
        } } }),
    ] {
        let run = Run::start(vec![Answer::Stream(vec![event])]);
        let output = run.run();
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains("the input is wrong"));
        assert_eq!(run.fake.requests().len(), 1);
        assert_eq!(run.events(), ["end"]);
    }
}

#[test]
fn a_task_refused_inside_the_stream_ends_the_run_with_the_apis_message() {
    let run = Run::start(vec![Answer::Stream(vec![refused_in_stream()])]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains(REFUSED_MESSAGE));
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(run.events(), ["end"]);
    assert_eq!(run.transcript(), vec![user(TASK)]);
    assert!(kept_transcripts(&run).is_empty());
}

#[test]
fn a_transcript_refused_in_mid_run_is_started_again_from_the_task() {
    let rejection = json!({ "error": { "message": "the input is wrong" } });
    for (refusal, error) in [
        (
            Answer::Stream(vec![refused_in_stream()]),
            refused_in_stream().to_string(),
        ),
        (
            Answer::Status(400, rejection.clone()),
            format!("status 400: {rejection}"),
        ),
        (
            Answer::Status(422, rejection.clone()),
            format!("status 422: {rejection}"),
        ),
    ] {
        let first = call("c1", "echo one > note");
        let second_refusal = match &refusal {
            Answer::Stream(events) => Answer::Stream(events.clone()),
            Answer::Status(status, body) => Answer::Status(*status, body.clone()),
            _ => unreachable!("test only uses stream or status"),
        };
        let run = Run::start(vec![
            stream(std::slice::from_ref(&first)),
            refusal,
            second_refusal,
            stream(&[message("Done.")]),
        ]);
        let finished = run.run();
        assert!(finished.status.success());
        let inputs = run.inputs();
        assert_eq!(inputs.len(), 4);
        assert_eq!(inputs[1].len(), 3);
        assert_eq!(inputs[2].len(), 3);
        assert_eq!(inputs[2][0], user(TASK));
        assert_eq!(inputs[2][1], sent(first));
        assert_eq!(output(&inputs[2][2]), ROLLBACK_OUTPUT_STUB);
        assert_eq!(inputs[3], vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
        assert!(!text(&inputs[3][1]).contains("transcripts/"));
        assert!(!text(&inputs[3][1]).contains(&error));
        assert_eq!(kept_transcript_named(&run, "1.json"), inputs[1]);
        assert_eq!(kept_transcript_named(&run, "1-2.json"), inputs[2]);
        assert_eq!(kept_transcripts(&run), ["1-2.json", "1.json"]);
        assert_eq!(
            std::fs::read_to_string(run.workdir.join("note")).expect("the note"),
            "one\n"
        );
        assert_eq!(
            run.events(),
            ["model", "tool", "rejected", "rejected", "model", "end"]
        );
        let journal = run.journal();
        assert_eq!(journal[2]["action"], "rollback");
        assert_eq!(journal[2]["turn"], 1);
        assert_eq!(journal[2]["error"], error);
        assert_eq!(journal[2]["kept"], "transcripts/1.json");
        assert!(journal[2]["at"].is_u64());
        assert_eq!(journal[3]["action"], "reset");
        assert_eq!(journal[3]["turn"], 1);
        assert_eq!(journal[3]["error"], error);
        assert_eq!(journal[3]["kept"], "transcripts/1-2.json");
        assert!(journal[3]["at"].is_u64());
        let transcript = run.transcript();
        assert_eq!(transcript[..2], inputs[3][..]);
        assert_eq!(transcript[2], sent(message("Done.")));
        assert_eq!(transcript.len(), 3);
        let lines = trace(&finished);
        assert_eq!(
            traced_inputs(&lines),
            [inputs[0].clone(), inputs[3].clone()]
        );
    }
}

#[test]
fn a_transcript_refused_again_right_after_it_was_started_again_ends_the_run() {
    let run = Run::start(vec![
        stream(&[call("c1", "echo one > note")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains(REFUSED_MESSAGE));
    assert_eq!(run.fake.requests().len(), 4);
    assert_eq!(
        run.events(),
        ["model", "tool", "rejected", "rejected", "end"]
    );
    assert_eq!(kept_transcripts(&run), ["1-2.json", "1.json"]);
    let again = run.run();
    assert_eq!(again.status.code(), Some(1));
    assert_eq!(run.fake.requests().len(), 5);
    assert_eq!(kept_transcripts(&run), ["1-2.json", "1.json"]);
}

#[test]
fn repeated_refusals_stop_after_refusals_max() {
    let run = Run::start(vec![
        stream(&[call("c1", "echo one")]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[call("c2", "echo two")]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[call("c3", "echo three")]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    run.config_set("refusals_max", json!(2));
    let result = run.run();
    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("gave up after 2 refused transcripts: "));
    assert!(stderr.contains(REFUSED_MESSAGE));
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 6);
    assert_eq!(output(&inputs[2][2]), ROLLBACK_OUTPUT_STUB);
    assert_eq!(output(&inputs[4][4]), ROLLBACK_OUTPUT_STUB);
    assert_eq!(kept_transcripts(&run), ["1.json", "2.json", "3.json"]);
    assert_eq!(run.transcript(), vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
    assert_eq!(
        run.events(),
        [
            "model", "tool", "rejected", "model", "tool", "rejected", "model", "tool", "rejected",
            "end"
        ]
    );
    let journal = run.journal();
    assert_eq!(journal[2]["action"], "rollback");
    assert_eq!(journal[5]["action"], "rollback");
    assert_eq!(journal[8]["action"], "reset");
    let end = journal.last().expect("an end event");
    assert_eq!(end["reason"], "failed");
    assert!(
        end["error"]
            .as_str()
            .expect("an error")
            .starts_with("gave up after 2 refused transcripts: ")
    );
}

#[test]
fn a_mid_run_refusal_ends_immediately_when_refusals_max_is_zero() {
    let run = Run::start(vec![
        stream(&[call("c1", "echo one")]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    run.config_set("refusals_max", json!(0));
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 0 refused transcripts: "));
    assert!(stderr.contains(REFUSED_MESSAGE));
    assert_eq!(run.fake.requests().len(), 2);
    assert_eq!(run.events(), ["model", "tool", "end"]);
    assert!(kept_transcripts(&run).is_empty());
}

#[test]
fn failed_calls_are_retried() {
    let run = Run::start(vec![
        Answer::Status(503, json!({ "error": { "message": "overloaded" } })),
        Answer::Status(429, json!({ "error": { "code": "rate_limit_exceeded" } })),
        Answer::Stream(vec![
            json!({ "type": "response.output_item.done", "item": message("Half") }),
        ]),
        Answer::Stream(vec![
            json!({ "type": "response.failed", "response": { "error": { "code": "server_error" } } }),
        ]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.fake.requests().len(), 5);
    assert_eq!(run.result(), "Done.");
    assert_eq!(
        run.events(),
        ["retry", "retry", "retry", "retry", "model", "end"]
    );
    assert_eq!(run.transcript(), vec![user(TASK), sent(message("Done."))]);
}

#[test]
fn a_lost_connection_is_retried_beyond_the_configured_count() {
    let mut answers = Vec::new();
    for _ in 0..=RETRIES {
        answers.push(Answer::Hangup);
        answers.push(half());
    }
    answers.push(stream(&[message("Done.")]));
    let run = Run::start(answers);
    run.run_to_reply();
    let lost = 2 * (RETRIES as usize + 1);
    assert_eq!(run.fake.requests().len(), lost + 1);
    assert_eq!(run.result(), "Done.");
    let journal = run.journal();
    assert_eq!(journal.len(), lost + 2);
    for (index, event) in journal[..lost].iter().enumerate() {
        assert_eq!(event["event"], "retry");
        assert_eq!(event["retry"], index + 1);
    }
    assert!(
        journal[0]["reason"]
            .as_str()
            .expect("a reason")
            .contains("failed: io: ")
    );
    assert_eq!(
        journal[1]["reason"],
        "the stream ended before response.completed"
    );
    assert_eq!(journal[lost]["event"], "model");
    assert_eq!(run.transcript(), vec![user(TASK), sent(message("Done."))]);
}

#[test]
fn a_refused_connection_is_retried_until_the_agent_is_stopped() {
    let run = Run::start(Vec::new());
    let config_path = run.session.join("config.json");
    let mut config: Value =
        serde_json::from_slice(&std::fs::read(&config_path).expect("read the config"))
            .expect("a JSON config");
    config["api_base"] = json!(REFUSING_API_BASE);
    std::fs::write(&config_path, config.to_string()).expect("write the config");
    let mut agent = run.agent().spawn().expect("start the agent");
    let journal_path = run.session.join("journal.jsonl");
    wait_for("more retries than the configured count", || {
        std::fs::read_to_string(&journal_path)
            .is_ok_and(|journal| journal.lines().count() > 2 * RETRIES as usize)
    });
    assert!(agent.try_wait().expect("poll the agent").is_none());
    agent.kill().expect("kill the agent");
    agent.wait().expect("wait for the agent");
    assert!(run.fake.requests().is_empty());
    let journal = run.journal();
    assert!(journal.iter().all(|event| event["event"] == "retry"));
    assert!(
        journal[0]["reason"]
            .as_str()
            .expect("a reason")
            .contains("Connection refused")
    );
}

#[test]
fn an_agent_killed_while_it_journals_leaves_whole_lines() {
    let run = Run::start(Vec::new());
    let config_path = run.session.join("config.json");
    let mut config: Value =
        serde_json::from_slice(&std::fs::read(&config_path).expect("read the config"))
            .expect("a JSON config");
    config["api_base"] = json!(REFUSING_API_BASE);
    std::fs::write(&config_path, config.to_string()).expect("write the config");
    let journal_path = run.session.join("journal.jsonl");
    let lines =
        || std::fs::read_to_string(&journal_path).map_or(0, |journal| journal.lines().count());
    for _ in 0..KILLS_WHILE_JOURNALING {
        let before = lines();
        let mut agent = run.agent().spawn().expect("start the agent");
        wait_for("further retries", || lines() > before + RETRIES as usize);
        agent.kill().expect("kill the agent");
        agent.wait().expect("wait for the agent");
        let written = std::fs::read_to_string(&journal_path).expect("read the journal");
        assert!(written.ends_with('\n'), "the journal ends in half a line");
    }
    assert!(run.journal().iter().all(|event| event["event"] == "retry"));
}

#[test]
fn a_journal_left_without_a_line_end_gets_one_before_the_next_event() {
    let run = Run::start(vec![stream(&[message("Done.")])]);
    let journal_path = run.session.join("journal.jsonl");
    let torn = r#"{"event":"retry","retry":1,"reas"#;
    std::fs::write(&journal_path, format!("{{\"event\":\"tool\"}}\n{torn}"))
        .expect("write a torn journal");
    run.run_to_reply();
    let written = std::fs::read_to_string(&journal_path).expect("read the journal");
    let lines: Vec<&str> = written.lines().collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[1], torn);
    for (line, event) in [(lines[2], "model"), (lines[3], "end")] {
        let line: Value = serde_json::from_str(line).expect("a JSON journal line");
        assert_eq!(line["event"], event);
    }
    assert!(written.ends_with('\n'));
}

#[test]
fn lost_connections_do_not_use_up_the_retries_of_server_errors() {
    let mut answers = vec![Answer::Hangup, half()];
    for _ in 0..RETRIES {
        answers.push(Answer::Status(
            500,
            json!({ "error": { "message": "broken" } }),
        ));
    }
    answers.push(Answer::Hangup);
    answers.push(stream(&[message("Done.")]));
    let run = Run::start(answers);
    run.run_to_reply();
    assert_eq!(run.fake.requests().len(), RETRIES as usize + 4);
    assert_eq!(run.journal()[RETRIES as usize + 2]["retry"], RETRIES + 3);
}

#[test]
fn server_errors_among_lost_connections_stop_at_the_configured_count() {
    let mut answers = vec![Answer::Hangup, half()];
    for _ in 0..=RETRIES {
        answers.push(Answer::Status(
            500,
            json!({ "error": { "message": "broken" } }),
        ));
    }
    let run = Run::start(answers);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("gave up after 4 retries"));
    assert_eq!(run.fake.requests().len(), RETRIES as usize + 3);
    let journal = run.journal();
    assert_eq!(journal.len(), RETRIES as usize + 3);
    assert_eq!(journal[RETRIES as usize + 2]["reason"], "failed");
}

#[test]
fn a_reply_cut_off_keeps_its_complete_items_and_the_run_goes_on() {
    let reasoning = json!({
        "type": "reasoning",
        "id": "rs_1",
        "summary": [],
        "encrypted_content": "sealed",
    });
    let mut said = message("The first half is done.");
    said["status"] = json!("completed");
    let mut unfinished = message("The second ha");
    unfinished["status"] = json!("incomplete");
    let details = json!({ "reason": "max_output_tokens" });
    let run = Run::start(vec![
        cut_off(&[reasoning.clone(), said.clone(), unfinished], &details),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(
        inputs[1],
        vec![
            user(TASK),
            sent(reasoning),
            sent(said),
            user(r#"[agent] the model's reply was cut off: {"reason":"max_output_tokens"}"#),
        ]
    );
    assert_eq!(run.events(), ["model", "model", "end"]);
    let journal = run.journal();
    assert_eq!(journal[0]["incomplete"], details);
    assert!(journal[1].get("incomplete").is_none());
}

#[test]
fn a_reply_cut_off_for_another_reason_shows_the_reason() {
    let details = json!({ "reason": "content_filter" });
    let run = Run::start(vec![cut_off(&[], &details), stream(&[message("Done.")])]);
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(
        inputs[1][1],
        user(r#"[agent] the model's reply was cut off: {"reason":"content_filter"}"#)
    );
    assert_eq!(inputs[1].len(), 2);
    assert_eq!(run.events(), ["model", "model", "end"]);
}

#[test]
fn a_function_call_cut_off_is_neither_kept_nor_run() {
    let reasoning = json!({
        "type": "reasoning",
        "id": "rs_1",
        "summary": [],
        "encrypted_content": "sealed",
    });
    let mut unfinished = call("c1", "touch ran");
    unfinished["arguments"] = json!(r#"{"command":"touch ran"#);
    unfinished["status"] = json!("incomplete");
    let details = json!({ "reason": "max_output_tokens" });
    let run = Run::start(vec![
        cut_off(&[reasoning, unfinished], &details),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1].len(), 2);
    assert_eq!(
        inputs[1][1],
        user(r#"[agent] the model's reply was cut off: {"reason":"max_output_tokens"}"#)
    );
    assert!(!run.workdir.join("ran").exists());
    assert_eq!(run.events(), ["model", "model", "end"]);
    assert!(
        run.transcript().iter().all(|item| {
            item["type"] != "function_call" && item["type"] != "function_call_output"
        })
    );
}

#[test]
fn a_complete_call_in_a_reply_cut_off_is_run_and_answered() {
    let complete = call("c1", "touch ran");
    let details = json!({ "reason": "max_output_tokens" });
    let run = Run::start(vec![
        cut_off(std::slice::from_ref(&complete), &details),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let input = &run.inputs()[1];
    assert_eq!(input.len(), 4);
    assert_eq!(input[1], sent(complete));
    assert_eq!(input[2]["call_id"], "c1");
    assert!(output(&input[2]).starts_with("[exit 0, "));
    assert!(text(&input[3]).starts_with("[agent] the model's reply was cut off: "));
    assert!(run.workdir.join("ran").exists());
    assert_eq!(run.events(), ["model", "tool", "model", "end"]);
}

#[test]
fn a_model_call_that_stalls_is_cut_and_retried() {
    let run = Run::start_with(
        vec![half_stalled(), stream(&[message("Done.")])],
        LOGIN_LIFETIME_SECONDS,
        1,
    );
    run.run_to_reply();
    assert_eq!(run.fake.requests().len(), 2);
    assert_eq!(run.result(), "Done.");
    assert_eq!(run.events(), ["retry", "model", "end"]);
    assert_eq!(run.transcript(), vec![user(TASK), sent(message("Done."))]);
}

#[test]
fn model_calls_that_stall_stop_at_the_configured_count() {
    let answers = (0..=RETRIES).map(|_| half_stalled()).collect();
    let run = Run::start_with(answers, LOGIN_LIFETIME_SECONDS, 1);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    let printed = String::from_utf8_lossy(&output.stderr);
    assert!(
        printed.contains("gave up after 4 retries: the stream broke: timeout: "),
        "{printed}"
    );
    assert_eq!(run.fake.requests().len(), RETRIES as usize + 1);
    assert_eq!(run.journal()[RETRIES as usize]["reason"], "failed");
}

#[test]
fn a_completed_reply_without_usage_ends_the_run() {
    let run = Run::start(vec![Answer::Stream(vec![
        json!({ "type": "response.output_item.done", "item": message("Done.") }),
        json!({ "type": "response.completed", "response": {} }),
    ])]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(run.events(), ["end"]);
}

#[test]
fn retries_stop_at_the_configured_count() {
    let answers = (0..=RETRIES)
        .map(|_| Answer::Status(500, json!({ "error": { "message": "broken" } })))
        .collect();
    let run = Run::start(answers);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("gave up after 4 retries"));
    assert_eq!(run.fake.requests().len(), 5);
    let journal = run.journal();
    assert_eq!(journal.len(), 5);
    assert_eq!(journal[4]["reason"], "failed");
}

#[test]
fn a_rejected_request_without_an_edit_ends_the_run() {
    let run = Run::start(vec![Answer::Status(
        400,
        json!({ "error": { "message": "unknown model" } }),
    )]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown model"));
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(run.transcript(), vec![user(TASK)]);
}

#[test]
fn the_trace_on_standard_output_rebuilds_every_answered_request() {
    let first = call("c1", "echo one");
    let second = call("c2", "echo two");
    let third = call("c3", "echo three");
    let details = json!({ "reason": "max_output_tokens" });
    let run = Run::start(vec![
        stream(&[reasoning(), first.clone()]),
        overflowing(std::slice::from_ref(&second)),
        stream(std::slice::from_ref(&third)),
        Answer::Status(400, json!({ "error": { "message": "not an item" } })),
        cut_off(&[message("Half.")], &details),
        stream(&[message("Done.")]),
        stream(&[message("Done again.")]),
    ]);
    let finished = run.run();
    assert!(finished.status.success());
    assert!(finished.stderr.is_empty());
    let lines = trace(&finished);
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 6);
    let answered = [0, 1, 2, 4, 5].map(|request| inputs[request].clone());
    assert_eq!(traced_inputs(&lines), answered);
    let afresh: Vec<&Value> = lines.iter().map(|line| &line["afresh"]).collect();
    assert_eq!(afresh, [true, false, true, false, false]);
    assert_eq!(lines[1]["input"].as_array().expect("an input").len(), 3);
    assert_eq!(inputs[2][1], started_again(&run, 2));
    assert_eq!(output(&inputs[4][3]), ROLLBACK_OUTPUT_STUB);
    let turns: Vec<&Value> = lines.iter().map(|line| &line["turn"]).collect();
    assert_eq!(turns, [1, 2, 3, 4, 5]);
    assert_eq!(lines[0]["output"], json!([sent(reasoning()), sent(first)]));
    assert_eq!(lines[3]["output"], json!([sent(message("Half."))]));
    assert_eq!(lines[3]["incomplete"], details);
    assert!(lines[4].get("incomplete").is_none());
    assert_eq!(
        lines[4]["usage"],
        json!({ "input_tokens": 100, "cached_input_tokens": 40, "output_tokens": 10 })
    );
    assert!(lines[4]["at"].is_u64());
    let transcript = run.transcript();
    let again = run.run();
    assert!(again.status.success());
    let lines = trace(&again);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["afresh"], true);
    assert_eq!(lines[0]["turn"], 6);
    assert_eq!(lines[0]["input"], json!(transcript));
    assert_eq!(traced_inputs(&lines), [run.inputs()[6].clone()]);
    assert_eq!(lines[0]["output"], json!([sent(message("Done again."))]));
}

#[test]
fn a_failed_run_prints_no_trace_and_its_error_on_standard_error() {
    let run = Run::start(vec![Answer::Status(
        400,
        json!({ "error": { "message": "unknown model" } }),
    )]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("unknown model"));
}

#[test]
fn a_reply_over_the_window_starts_the_transcript_again_from_the_task() {
    let first = call(
        "c1",
        "echo one > note; cat \"$SMENOS_SESSION/transcript.json\" > before",
    );
    let run = Run::start(vec![
        overflowing(std::slice::from_ref(&first)),
        stream(&[message("Done.")]),
    ]);
    let finished = run.run();
    assert!(finished.status.success());
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1], vec![user(TASK), started_again(&run, 1)]);
    let kept = kept_transcript(&run, 1);
    assert_eq!(kept.len(), 3);
    assert_eq!(kept[0], user(TASK));
    assert_eq!(kept[1], sent(first));
    assert!(output(&kept[2]).starts_with("[exit 0, "));
    let before = std::fs::read_to_string(run.workdir.join("before")).expect("the transcript");
    let whole = std::fs::read_to_string(kept_transcript_path(&run, 1)).expect("the kept file");
    assert!(whole.starts_with(before.trim_end_matches("\n]}\n")));
    assert_eq!(
        std::fs::read_to_string(run.workdir.join("note")).expect("the note"),
        "one\n"
    );
    assert_eq!(run.events(), ["model", "tool", "overflow", "model", "end"]);
    let event = &run.journal()[2];
    assert_eq!(event["turn"], 1);
    assert_eq!(event["context_tokens"], 4010);
    assert_eq!(event["kept"], "transcripts/1.json");
    assert!(event["at"].is_u64());
    let transcript = run.transcript();
    assert_eq!(transcript[..2], inputs[1][..]);
    assert_eq!(transcript[2], sent(message("Done.")));
    assert_eq!(transcript.len(), 3);
    assert!(!run.session.join("state/accepted.json").exists());
    let lines = trace(&finished);
    assert_eq!(traced_inputs(&lines), inputs);
}

#[test]
fn an_overflowing_turn_that_writes_transcript_json_still_starts_again() {
    let edit = call("c1", "cp edited.json \"$SMENOS_SESSION/transcript.json\"");
    let run = Run::start(vec![
        overflowing(std::slice::from_ref(&edit)),
        stream(&[message("Done.")]),
    ]);
    let edited = json!({ "items": [user("A shorter task.")] });
    std::fs::write(run.workdir.join("edited.json"), edited.to_string()).expect("write the edit");
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1], vec![user(TASK), started_again(&run, 1)]);
    assert_eq!(kept_transcripts(&run), ["1.json"]);
    let kept = kept_transcript(&run, 1);
    assert_eq!(kept.len(), 3);
    assert_eq!(kept[0], user(TASK));
    assert_eq!(kept[1], sent(edit));
    assert!(output(&kept[2]).starts_with("[exit 0, "));
    assert_eq!(run.events(), ["model", "tool", "overflow", "model", "end"]);
}

#[test]
fn a_first_request_over_the_window_ends_the_agent_as_failed() {
    let over = || {
        stream_using(
            &[call("c1", "echo one > note")],
            OVER_WINDOW_INPUT_TOKENS,
            OVERFLOWING_OUTPUT_TOKENS,
        )
    };
    let run = Run::start(vec![over(), over()]);
    for requests in 1..=2 {
        let output = run.run();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "agent: the first request of the transcript had 4001 input tokens, over the window of 4000, and there is nothing to drop: raise context_window_tokens or shorten the task\n"
        );
        assert_eq!(run.fake.requests().len(), requests);
        assert_eq!(run.transcript(), vec![user(TASK)]);
    }
    assert!(!run.workdir.join("note").exists());
    assert!(kept_transcripts(&run).is_empty());
    assert_eq!(run.events(), ["model", "end", "model", "end"]);
    let journal = run.journal();
    assert_eq!(journal[0]["input_tokens"], 4001);
    assert_eq!(journal[1]["reason"], "failed");
    assert_eq!(journal[2]["turn"], 2);
}

#[test]
fn a_restarted_transcript_whose_first_request_is_over_the_window_is_not_started_again() {
    let run = Run::start(vec![
        overflowing(&[call("c1", "echo one")]),
        stream_using(
            &[call("c2", "echo two > note")],
            OVER_WINDOW_INPUT_TOKENS,
            OVERFLOWING_OUTPUT_TOKENS,
        ),
    ]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("4001 input tokens"));
    assert_eq!(run.fake.requests().len(), 2);
    assert!(!run.workdir.join("note").exists());
    assert_eq!(kept_transcripts(&run), ["1.json"]);
    assert_eq!(run.transcript(), vec![user(TASK), started_again(&run, 1)]);
    assert_eq!(run.events(), ["model", "tool", "overflow", "model", "end"]);
}

#[test]
fn a_last_reply_over_the_window_is_saved_and_the_next_run_gets_the_restarted_transcript() {
    let run = Run::start(vec![
        overflowing(&[message("Done.")]),
        stream(&[message("Done again.")]),
    ]);
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(run.transcript(), vec![user(TASK), started_again(&run, 1)]);
    assert_eq!(kept_transcript(&run, 1)[1], sent(message("Done.")));
    std::fs::write(run.session.join("inbox/next.md"), "Go on.").expect("write an inbox file");
    run.run_to_reply();
    assert_eq!(run.result(), "Done again.");
    assert_eq!(
        run.inputs()[1],
        vec![user(TASK), started_again(&run, 1), user("Go on.")]
    );
    assert_eq!(run.events(), ["model", "overflow", "end", "model", "end"]);
}

#[test]
fn a_restarted_transcript_has_the_task_as_it_is_then() {
    let run = Run::start(vec![
        overflowing(&[call(
            "c1",
            "printf 'Count the lines.\\n' > \"$SMENOS_SESSION/task.md\"",
        )]),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs[0], vec![user(TASK)]);
    assert_eq!(
        inputs[1],
        vec![user("Count the lines.\n"), started_again(&run, 1)]
    );
    assert_eq!(kept_transcript(&run, 1)[0], user(TASK));
}

#[test]
fn two_overflows_in_one_session_keep_two_transcripts() {
    let second = call("c2", "echo two");
    let run = Run::start(vec![
        overflowing(&[call("c1", "echo one")]),
        overflowing(std::slice::from_ref(&second)),
        stream(&[message("Done.")]),
    ]);
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs[1], vec![user(TASK), started_again(&run, 1)]);
    assert_eq!(inputs[2], vec![user(TASK), started_again(&run, 2)]);
    assert_eq!(kept_transcripts(&run), ["1.json", "2.json"]);
    assert_eq!(kept_transcript(&run, 1).len(), 3);
    let kept = kept_transcript(&run, 2);
    assert_eq!(kept.len(), 4);
    assert_eq!(kept[..2], inputs[1][..]);
    assert_eq!(kept[2], sent(second));
    let overflows: Vec<Value> = run
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "overflow")
        .map(|event| event["kept"].clone())
        .collect();
    assert_eq!(overflows, ["transcripts/1.json", "transcripts/2.json"]);
}
