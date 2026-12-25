use super::*;

#[test]
fn anthropic_api_key_runs_tools_preserves_thinking_and_counts_usage() {
    let thinking = json!({
        "type": "thinking",
        "thinking": "Let me count the files.",
        "signature": "sig-123",
    });
    let tool = json!({
        "type": "tool_use",
        "id": "toolu_1",
        "name": "bash",
        "input": { "command": "printf 'hello\\n'" },
    });
    let run = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[thinking.clone(), tool.clone()],
                "tool_use",
                50,
                30,
                120,
                40,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Counted." })],
                "end_turn",
                10,
                20,
                200,
                15,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = run.run();
    assert!(
        output.status.success(),
        "agent failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(run.result(), "Counted.");
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/messages");
    assert_eq!(requests[0].header("x-api-key"), "sk-ant-api03-fixture");
    assert_eq!(requests[0].header("anthropic-version"), "2023-06-01");
    assert!(
        !requests[0]
            .headers
            .iter()
            .any(|(key, _)| matches!(key.as_str(), "authorization" | "anthropic-beta" | "x-app"))
    );
    let first_body = requests[0].json();
    assert_eq!(first_body["model"], "claude-opus-5-5");
    assert_eq!(first_body["max_tokens"], 16384);
    assert_eq!(
        first_body["system"],
        json!([{ "type": "text", "text": PROMPT }])
    );
    assert_eq!(first_body["thinking"], json!({ "type": "adaptive" }));
    assert_eq!(first_body["output_config"], json!({ "effort": "high" }));
    assert_eq!(
        first_body["tool_choice"],
        json!({ "type": "auto", "disable_parallel_tool_use": true })
    );
    assert_eq!(first_body["cache_control"], json!({ "type": "ephemeral" }));
    assert_eq!(first_body["stream"], true);
    assert_eq!(first_body["messages"], json!([anthropic_user(TASK)]));
    let second_messages = requests[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second_messages.len(), 3);
    assert_eq!(
        second_messages[1],
        json!({ "role": "assistant", "content": [thinking, tool] })
    );
    assert_eq!(second_messages[2]["role"], "user");
    let merged = second_messages[2]["content"]
        .as_array()
        .expect("merged user blocks");
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0]["type"], "tool_result");
    assert_eq!(merged[0]["tool_use_id"], "toolu_1");
    assert!(
        merged[0]["content"]
            .as_str()
            .expect("tool output")
            .starts_with("hello\n[exit 0, ")
    );
    let journal = run.journal();
    assert_eq!(journal[0]["event"], "model");
    assert_eq!(journal[0]["input_tokens"], 200);
    assert_eq!(journal[0]["cached_input_tokens"], 120);
    assert_eq!(journal[0]["output_tokens"], 40);
    assert_eq!(journal[2]["event"], "model");
    assert_eq!(journal[2]["input_tokens"], 230);
    assert_eq!(journal[2]["cached_input_tokens"], 200);
    assert_eq!(journal[2]["output_tokens"], 15);
    let mut printed = output.stdout;
    printed.extend(output.stderr);
    printed.extend(std::fs::read(run.session.join("journal.jsonl")).expect("journal"));
    let printed = String::from_utf8(printed).expect("UTF-8");
    assert!(!printed.contains("sk-ant-api03-fixture"));
}

#[test]
fn anthropic_reasoning_effort_off_disables_thinking() {
    for effort in ["none", "off"] {
        let run = start_anthropic(
            vec![anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Done." })],
                "end_turn",
                20,
                0,
                0,
                5,
            ))],
            json!({ "api_key": "sk-ant-api03-fixture" }),
        );
        run.config_set("reasoning_effort", json!(effort));
        run.run_to_reply();
        let body = run.fake.requests()[0].json();
        assert_eq!(body["thinking"], json!({ "type": "disabled" }));
        assert!(body.get("output_config").is_none());
    }
}

#[test]
fn anthropic_auth_errors_and_expired_token_fail_fast() {
    for status in [401, 403] {
        let api_run = start_anthropic(
            vec![Answer::Status(
                status,
                json!({ "type": "error", "error": { "type": "authentication_error", "message": "Invalid key" } }),
            )],
            json!({ "api_key": "sk-ant-api03-bad" }),
        );
        let output = api_run.run();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(api_run.fake.requests().len(), 1);
        assert!(String::from_utf8_lossy(&output.stderr).contains(&format!("answered {status}")));
    }

    let expired_key = start_anthropic(
        vec![],
        json!({ "api_key": "sk-ant-api03-old", "expires_at": 1 }),
    );
    let output = expired_key.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(expired_key.fake.requests().is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("has expired"));
}

#[test]
fn anthropic_usage_limit_402_exits_3_while_429_retries() {
    let transient = start_anthropic(
        vec![
            Answer::Status(
                429,
                json!({ "type": "error", "error": { "type": "rate_limit_error", "message": "Per-minute limit" } }),
            ),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Retried." })],
                "end_turn",
                10,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    transient.run_to_reply();
    assert_eq!(transient.result(), "Retried.");
    assert_eq!(transient.events(), ["retry", "model", "end"]);

    let limited = start_anthropic(
        vec![Answer::Status(
            402,
            json!({
                "type": "error",
                "error": {
                    "type": "billing_error",
                    "message": "Usage limit reached.",
                },
            }),
        )],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = limited.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Usage limit reached."));
    assert_eq!(limited.fake.requests().len(), 1);
    let journal = limited.journal();
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "usage_limit");
}

#[test]
fn anthropic_truncated_reply_drops_incomplete_tool_use_and_continues() {
    let truncated = vec![
        json!({
            "type": "message_start",
            "message": {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [],
                "usage": { "input_tokens": 20, "output_tokens": 1 },
            },
        }),
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "text", "text": "" },
        }),
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "text_delta", "text": "Partial answer." },
        }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": { "type": "tool_use", "id": "toolu_cut", "name": "bash", "input": {} },
        }),
        json!({
            "type": "content_block_delta",
            "index": 1,
            "delta": { "type": "input_json_delta", "partial_json": "{\"command\":\"touch ran" },
        }),
        json!({ "type": "content_block_stop", "index": 1 }),
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": "max_tokens" },
            "usage": { "output_tokens": 50 },
        }),
        json!({ "type": "message_stop" }),
    ];
    let run = start_anthropic(
        vec![
            anthropic_stream(truncated),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Finished." })],
                "end_turn",
                30,
                0,
                20,
                10,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Finished.");
    assert!(!run.workdir.join("ran").exists());
    let second = run.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(
        second[1],
        json!({ "role": "assistant", "content": [{ "type": "text", "text": "Partial answer." }] })
    );
    assert!(
        second[2]["content"][0]["text"]
            .as_str()
            .expect("cutoff")
            .contains("[agent] the model's reply was cut off: {\"reason\":\"max_tokens\"}")
    );
}

#[test]
fn anthropic_ignores_bash_transcript_edits_and_resumes_interrupted_call() {
    let edit_call = json!({
        "type": "tool_use",
        "id": "toolu_edit",
        "name": "bash",
        "input": { "command": "cp edited.json \"$SMENOS_SESSION/transcript.json\"" },
    });
    let run = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                std::slice::from_ref(&edit_call),
                "tool_use",
                20,
                0,
                0,
                10,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Done." })],
                "end_turn",
                20,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let edited = json!({
        "items": [
            anthropic_user("Summary."),
        ]
    });
    std::fs::write(run.workdir.join("edited.json"), edited.to_string()).expect("write edited");
    run.run_to_reply();
    let transcript = run.transcript();
    assert_eq!(transcript.len(), 4);
    assert_eq!(transcript[0], anthropic_user(TASK));
    assert_eq!(
        transcript[1],
        json!({ "role": "assistant", "content": [edit_call] })
    );
    assert_eq!(transcript[2]["content"][0]["tool_use_id"], "toolu_edit");
    assert_eq!(
        transcript[3],
        json!({ "role": "assistant", "content": [{ "type": "text", "text": "Done." }] })
    );
    assert_eq!(run.events(), ["model", "tool", "model", "end"]);
    assert!(!run.session.join("state/accepted.json").exists());

    let interrupted = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({
                    "type": "tool_use",
                    "id": "toolu_wait",
                    "name": "bash",
                    "input": { "command": WAITING_COMMAND },
                })],
                "tool_use",
                20,
                0,
                0,
                10,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Resumed." })],
                "end_turn",
                30,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let mut agent = interrupted.agent().spawn().expect("spawn");
    let pid = interrupted.wait_for_started();
    agent.kill().expect("kill");
    agent.wait().expect("wait");
    interrupted.release(&pid);
    interrupted.run_to_reply();
    assert_eq!(interrupted.result(), "Resumed.");
    let second = interrupted.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second[2]["content"][0]["type"], "tool_result");
    assert_eq!(second[2]["content"][0]["tool_use_id"], "toolu_wait");
    assert!(
        second[2]["content"][0]["content"]
            .as_str()
            .expect("lost note")
            .contains("the agent process stopped before this call finished")
    );
}

#[test]
fn anthropic_config_validation_and_provider_mismatch_are_rejected() {
    let with_auth_base = Run::start(vec![]);
    with_auth_base.config_set("auth_base", json!("https://auth.openai.com"));
    with_auth_base.config_set("provider", json!("anthropic"));
    with_auth_base.config_set("max_output_tokens", json!(4096));
    let output = with_auth_base.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unknown field `auth_base`"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let missing_max = start_anthropic(vec![], json!({ "api_key": "sk-ant-api03-fixture" }));
    let path = missing_max.session.join("config.json");
    let mut cfg: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
    cfg.as_object_mut()
        .expect("object")
        .remove("max_output_tokens");
    std::fs::write(&path, cfg.to_string()).expect("write");
    let output = missing_max.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("max_output_tokens is required for provider \"anthropic\"")
    );

    let zero_max = start_anthropic(vec![], json!({ "api_key": "sk-ant-api03-fixture" }));
    zero_max.config_set("max_output_tokens", json!(0));
    let output = zero_max.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("max_output_tokens is 0"));

    let switched = Run::start(vec![stream(&[message("First.")])]);
    switched.run_to_reply();
    let path = switched.session.join("config.json");
    let mut cfg: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
    cfg["provider"] = json!("anthropic");
    cfg["max_output_tokens"] = json!(4096);
    std::fs::write(&path, cfg.to_string()).expect("write");
    let output = switched.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("this session ran with provider"));
}

#[test]
fn anthropic_adversarial_stream_and_credential_edge_cases() {
    let null_signature_and_empty_text = vec![
        json!({
            "type": "message_start",
            "message": {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [],
                "usage": { "input_tokens": 20, "output_tokens": 1 },
            },
        }),
        json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "thinking", "thinking": null, "signature": null },
        }),
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "thinking_delta", "thinking": "Step 1." },
        }),
        json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "signature_delta", "signature": "sig-from-null" },
        }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": { "type": "text", "text": "" },
        }),
        json!({ "type": "content_block_stop", "index": 1 }),
        json!({
            "type": "content_block_start",
            "index": 2,
            "content_block": { "type": "tool_use", "id": "toolu_ok", "name": "bash", "input": {} },
        }),
        json!({
            "type": "content_block_delta",
            "index": 2,
            "delta": { "type": "input_json_delta", "partial_json": "{\"command\":\"echo ok\"}" },
        }),
        json!({ "type": "content_block_stop", "index": 2 }),
        json!({
            "type": "message_delta",
            "delta": { "stop_reason": "tool_use" },
            "usage": { "output_tokens": 25 },
        }),
        json!({ "type": "message_stop" }),
    ];
    let run = start_anthropic(
        vec![
            anthropic_stream(null_signature_and_empty_text),
            Answer::Status(
                413,
                json!({ "type": "error", "error": { "type": "request_too_large", "message": "too large" } }),
            ),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Done." })],
                "end_turn",
                15,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Done.");
    let second_messages = run.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(
        second_messages[1]["content"],
        json!([
            { "type": "thinking", "thinking": "Step 1.", "signature": "sig-from-null" },
            { "type": "tool_use", "id": "toolu_ok", "name": "bash", "input": { "command": "echo ok" } },
        ])
    );
    assert!(run.events().contains(&"rejected".to_owned()));

    let overflow_refresh = Run::start_expiring(
        vec![Answer::Status(
            200,
            json!({ "access_token": "fresh", "refresh_token": "r2", "expires_in": u64::MAX }),
        )],
        60,
    );
    let output = overflow_refresh.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("did not answer with access_token, refresh_token and expires_in")
    );

    let newline_token = start_anthropic(vec![], json!({ "api_key": "sk-ant-api03-fixture\n" }));
    let output = newline_token.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(newline_token.fake.requests().is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("has no valid non-empty string api_key")
    );

    let ro_run = start_anthropic(
        vec![Answer::Status(
            401,
            json!({ "type": "error", "error": { "type": "authentication_error", "message": "bad key" } }),
        )],
        json!({ "api_key": "sk-ant-api03-readonly" }),
    );
    let ro_dir = ro_run.root.join("ro-auth");
    std::fs::create_dir_all(&ro_dir).expect("create ro dir");
    let ro_file = ro_dir.join("claude.json");
    std::fs::write(&ro_file, r#"{"api_key":"sk-ant-api03-readonly"}"#).expect("write ro auth");
    ro_run.config_set("auth_file", json!(ro_file));
    std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o500)).expect("chmod 500");
    let output = ro_run.run();
    std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 700");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("answered 401"), "{stderr}");
    assert!(!stderr.contains("cannot lock"), "{stderr}");
}

#[test]
fn anthropic_pause_turn_continues_and_recovers() {
    let thinking = json!({
        "type": "thinking",
        "thinking": "Working through part one.",
        "signature": "sig-pause-1",
    });
    let partial = json!({ "type": "text", "text": "Partial draft." });
    let with_text = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[thinking.clone(), partial.clone()],
                "pause_turn",
                50,
                0,
                10,
                30,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Complete answer." })],
                "end_turn",
                60,
                0,
                20,
                15,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = with_text.run();
    assert!(
        output.status.success(),
        "agent failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(with_text.result(), "Complete answer.");
    let requests = with_text.fake.requests();
    assert_eq!(requests.len(), 2);
    let second_messages = requests[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second_messages.len(), 3);
    assert_eq!(
        second_messages[1],
        json!({ "role": "assistant", "content": [thinking, partial] })
    );
    assert!(
        second_messages[2]["content"][0]["text"]
            .as_str()
            .expect("pause notice")
            .contains("[agent] the model's reply was cut off: {\"reason\":\"pause_turn\"}")
    );
    let journal = with_text.journal();
    assert_eq!(with_text.events(), ["model", "model", "end"]);
    assert_eq!(journal[0]["incomplete"], json!({ "reason": "pause_turn" }));
    assert!(journal[1].get("incomplete").is_none());
    let traced = trace(&output);
    assert_eq!(traced.len(), 2);
    assert_eq!(traced[0]["incomplete"], json!({ "reason": "pause_turn" }));

    let thinking_only_pause = json!({
        "type": "thinking",
        "thinking": "Paused before emitting text.",
        "signature": "sig-pause-2",
    });
    let empty_pause = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                std::slice::from_ref(&thinking_only_pause),
                "pause_turn",
                40,
                0,
                0,
                25,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Resumed after pause." })],
                "end_turn",
                50,
                0,
                0,
                10,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    empty_pause.run_to_reply();
    assert_eq!(empty_pause.result(), "Resumed after pause.");
    let second_messages = empty_pause.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second_messages.len(), 1);
    assert_eq!(second_messages[0]["role"], "user");
    let merged = second_messages[0]["content"]
        .as_array()
        .expect("merged user blocks");
    assert!(merged.iter().any(|block| {
        block["text"]
            .as_str()
            .is_some_and(|t| t.contains("pause_turn"))
    }));
    assert_eq!(empty_pause.journal()[0]["output_tokens"], 25);

    let exhausted = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                std::slice::from_ref(&thinking_only_pause),
                "pause_turn",
                40,
                0,
                0,
                25,
            )),
            anthropic_stream(anthropic_reply_events(
                std::slice::from_ref(&thinking_only_pause),
                "pause_turn",
                45,
                0,
                0,
                25,
            )),
            anthropic_stream(anthropic_reply_events(
                std::slice::from_ref(&thinking_only_pause),
                "pause_turn",
                50,
                0,
                0,
                25,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    exhausted.config_set("retries", json!(2));
    let output = exhausted.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(!exhausted.session.join("result.md").exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 2 retries"), "{stderr}");
    assert!(stderr.contains("pause_turn"), "{stderr}");
    assert_eq!(exhausted.fake.requests().len(), 3);
    assert_eq!(exhausted.events(), ["model", "model", "model", "end"]);
    assert_eq!(exhausted.journal()[3]["reason"], "failed");
}

#[test]
fn anthropic_turn_one_empty_reply_retries_and_fails_when_exhausted() {
    let recovered = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(&[], "end_turn", 30, 0, 0, 0)),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Recovered on turn 2." })],
                "end_turn",
                35,
                0,
                20,
                12,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    recovered.run_to_reply();
    assert_eq!(recovered.result(), "Recovered on turn 2.");
    assert_eq!(recovered.fake.requests().len(), 2);
    let second_messages = recovered.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second_messages.len(), 1);
    assert_eq!(second_messages[0]["role"], "user");
    let merged = second_messages[0]["content"]
        .as_array()
        .expect("merged user blocks");
    assert!(merged.iter().any(|block| {
        block["text"]
            .as_str()
            .is_some_and(|t| t.contains("no text or tool call"))
    }));
    let journal = recovered.journal();
    assert_eq!(recovered.events(), ["model", "model", "end"]);
    assert_eq!(journal[0]["input_tokens"], 30);
    assert_eq!(journal[0]["output_tokens"], 0);
    assert!(journal[0].get("incomplete").is_none());

    let exhausted = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(&[], "end_turn", 30, 0, 0, 0)),
            anthropic_stream(anthropic_reply_events(&[], "end_turn", 35, 0, 0, 0)),
            anthropic_stream(anthropic_reply_events(&[], "end_turn", 40, 0, 0, 0)),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    exhausted.config_set("retries", json!(2));
    let output = exhausted.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(!exhausted.session.join("result.md").exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 2 retries"), "{stderr}");
    assert!(stderr.contains("no text or tool call"), "{stderr}");
    assert_eq!(exhausted.fake.requests().len(), 3);
    assert_eq!(exhausted.events(), ["model", "model", "model", "end"]);
    assert_eq!(exhausted.journal()[3]["reason"], "failed");

    let zero_retries = start_anthropic(
        vec![anthropic_stream(anthropic_reply_events(
            &[],
            "end_turn",
            30,
            0,
            0,
            0,
        ))],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    zero_retries.config_set("retries", json!(0));
    let output = zero_retries.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(!zero_retries.session.join("result.md").exists());
    assert_eq!(zero_retries.fake.requests().len(), 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 0 retries"), "{stderr}");
}

#[test]
fn anthropic_mid_run_thinking_only_reply_continues_without_empty_exit() {
    let tool_one = json!({
        "type": "tool_use",
        "id": "toolu_1",
        "name": "bash",
        "input": { "command": "echo first" },
    });
    let tool_two = json!({
        "type": "tool_use",
        "id": "toolu_2",
        "name": "bash",
        "input": { "command": "echo second" },
    });
    let run = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[
                    json!({ "type": "thinking", "thinking": "Run first check.", "signature": "sig-1" }),
                    tool_one,
                ],
                "tool_use",
                40,
                0,
                0,
                30,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({
                    "type": "thinking",
                    "thinking": "Long internal reasoning without text or tool call.",
                    "signature": "sig-2",
                })],
                "end_turn",
                60,
                0,
                20,
                250,
            )),
            anthropic_stream(anthropic_reply_events(
                &[
                    json!({ "type": "thinking", "thinking": "Whitespace only.", "signature": "sig-3" }),
                    json!({ "type": "text", "text": "   \n\t " }),
                ],
                "end_turn",
                70,
                0,
                20,
                80,
            )),
            anthropic_stream(anthropic_reply_events(
                &[
                    json!({ "type": "thinking", "thinking": "Now call bash.", "signature": "sig-4" }),
                    tool_two,
                ],
                "tool_use",
                80,
                0,
                20,
                35,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "redacted_thinking", "data": "opaque-block" })],
                "end_turn",
                90,
                0,
                20,
                120,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "All done." })],
                "end_turn",
                100,
                0,
                20,
                15,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    run.config_set("retries", json!(2));
    run.run_to_reply();
    assert_eq!(run.result(), "All done.");
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 6);
    let after_thinking = requests[2].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(after_thinking.len(), 3);
    assert_eq!(after_thinking[2]["role"], "user");
    assert!(
        after_thinking[2]["content"]
            .as_array()
            .expect("user blocks")
            .iter()
            .any(|block| {
                block["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("no text or tool call"))
            })
    );
    let after_whitespace = requests[3].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(after_whitespace.len(), 3);
    let after_redacted = requests[5].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(after_redacted.len(), 5);
    assert_eq!(after_redacted[4]["role"], "user");
    let journal = run.journal();
    assert_eq!(
        run.events(),
        [
            "model", "tool", "model", "model", "model", "tool", "model", "model", "end"
        ]
    );
    assert_eq!(journal[2]["output_tokens"], 250);
    assert_eq!(journal[3]["output_tokens"], 80);
    assert_eq!(journal[6]["output_tokens"], 120);
    assert_eq!(journal[8]["reason"], "reply");
}

#[test]
fn anthropic_tool_use_stop_reason_without_tool_block_retries() {
    let run = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "About to call tool" })],
                "tool_use",
                20,
                0,
                0,
                10,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Finished." })],
                "end_turn",
                20,
                0,
                0,
                10,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Finished.");
    assert_eq!(run.events(), ["model", "retry", "model", "end"]);
    let state: Value = serde_json::from_slice(
        &std::fs::read(run.session.join("state/state.json")).expect("read state"),
    )
    .expect("state json");
    assert_eq!(state["input_tokens"], 40);
    assert_eq!(state["output_tokens"], 20);
}
