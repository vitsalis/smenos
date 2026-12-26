use super::*;

#[test]
fn anthropic_json_reply_filters_thinking_whitespace_and_validates_tool_use_and_refusal() {
    let anthropic_usage = json!({
        "input_tokens": 30,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 10,
        "output_tokens": 20,
    });
    let thinking_only_json = Answer::Json(json!({
        "id": "msg_json_1",
        "type": "message",
        "role": "assistant",
        "content": [
            { "type": "thinking", "thinking": "Only thinking.", "signature": "sig-1" },
            { "type": "text", "text": "   \n\t " }
        ],
        "stop_reason": "end_turn",
        "usage": anthropic_usage,
    }));
    let missing_tool_json = Answer::Json(json!({
        "id": "msg_json_2",
        "type": "message",
        "role": "assistant",
        "content": [{ "type": "text", "text": "Calling bash..." }],
        "stop_reason": "tool_use",
        "usage": anthropic_usage,
    }));
    let invalid_input_json = Answer::Json(json!({
        "id": "msg_json_3",
        "type": "message",
        "role": "assistant",
        "content": [{
            "type": "tool_use",
            "id": "toolu_bad",
            "name": "bash",
            "input": "not-an-object"
        }],
        "stop_reason": "tool_use",
        "usage": anthropic_usage,
    }));
    let valid_tool_with_noise_json = Answer::Json(json!({
        "id": "msg_json_4",
        "type": "message",
        "role": "assistant",
        "content": [
            { "type": "thinking", "thinking": "Unsigned should drop.", "signature": "" },
            { "type": "thinking", "thinking": "Signed kept.", "signature": "sig-kept" },
            { "type": "text", "text": "\n  \n" },
            {
                "type": "tool_use",
                "id": "toolu_json_1",
                "name": "bash",
                "input": { "command": "printf 'json-ok\\n'" }
            },
            { "type": "thinking", "thinking": "Trailing should drop.", "signature": "sig-trail" }
        ],
        "stop_reason": "tool_use",
        "usage": anthropic_usage,
    }));
    let mid_run_refusal_json = Answer::Json(json!({
        "id": "msg_json_5",
        "type": "message",
        "role": "assistant",
        "content": [],
        "stop_reason": "refusal",
        "usage": anthropic_usage,
    }));
    let final_json = Answer::Json(json!({
        "id": "msg_json_6",
        "type": "message",
        "role": "assistant",
        "content": [{ "type": "text", "text": "Anthropic JSON complete." }],
        "stop_reason": "end_turn",
        "usage": anthropic_usage,
    }));

    let run = start_anthropic(
        vec![
            thinking_only_json,
            missing_tool_json,
            invalid_input_json,
            valid_tool_with_noise_json,
            mid_run_refusal_json,
            final_json,
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    std::fs::create_dir_all(run.session.join("inbox")).expect("create inbox");
    std::fs::write(run.session.join("inbox/00-blank.md"), "  \n\t\n").expect("write blank inbox");
    std::fs::write(run.session.join("inbox/01-real.md"), "Check carefully.")
        .expect("write real inbox");
    run.run_to_reply();
    assert_eq!(run.result(), "Anthropic JSON complete.");
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 6);
    let first_user_blocks = requests[0].json()["messages"][0]["content"]
        .as_array()
        .expect("first user blocks")
        .clone();
    assert_eq!(
        first_user_blocks,
        vec![
            json!({ "type": "text", "text": TASK }),
            json!({ "type": "text", "text": "Check carefully." }),
        ]
    );
    let after_tool_messages = requests[4].json()["messages"]
        .as_array()
        .expect("messages after tool")
        .clone();
    assert_eq!(
        after_tool_messages[1]["content"],
        json!([
            { "type": "thinking", "thinking": "Signed kept.", "signature": "sig-kept" },
            {
                "type": "tool_use",
                "id": "toolu_json_1",
                "name": "bash",
                "input": { "command": "printf 'json-ok\\n'" }
            }
        ])
    );
    let after_refusal_messages = requests[5].json()["messages"]
        .as_array()
        .expect("messages after refusal rollback")
        .clone();
    assert_eq!(
        after_refusal_messages[2]["content"][0]["content"],
        ROLLBACK_OUTPUT_STUB
    );
    assert_eq!(
        run.events(),
        [
            "model", "model", "retry", "model", "retry", "model", "tool", "model", "rejected",
            "model", "end"
        ]
    );
    let state: Value = serde_json::from_slice(
        &std::fs::read(run.session.join("state/state.json")).expect("read state"),
    )
    .expect("state json");
    assert_eq!(state["input_tokens"], 240);
    assert_eq!(state["cached_input_tokens"], 60);
    assert_eq!(state["output_tokens"], 120);

    let fresh_recovered = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(&[], "refusal", 20, 0, 0, 5)),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Recovered from fresh refusal." })],
                "end_turn",
                25,
                0,
                0,
                10,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    fresh_recovered.run_to_reply();
    assert_eq!(fresh_recovered.result(), "Recovered from fresh refusal.");
    assert_eq!(fresh_recovered.events(), ["model", "retry", "model", "end"]);

    let fresh_sse_refusal = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(&[], "refusal", 20, 0, 0, 5)),
            anthropic_stream(anthropic_reply_events(&[], "refusal", 20, 0, 0, 5)),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    fresh_sse_refusal.config_set("retries", json!(1));
    let out = fresh_sse_refusal.run();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(fresh_sse_refusal.fake.requests().len(), 2);
    assert_eq!(
        fresh_sse_refusal.events(),
        ["model", "retry", "model", "end"]
    );
    let refusal_journal = fresh_sse_refusal.journal();
    let end_event = refusal_journal.last().expect("end event");
    assert_eq!(end_event["reason"], "failed");
    assert!(end_event.get("fatal").is_none());
    let refusal_state: Value = serde_json::from_slice(
        &std::fs::read(fresh_sse_refusal.session.join("state/state.json")).expect("read state"),
    )
    .expect("state json");
    assert_eq!(refusal_state["input_tokens"], 40);
    assert_eq!(refusal_state["output_tokens"], 10);

    let post_overflow_refusal = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({
                    "type": "tool_use",
                    "id": "toolu_ov",
                    "name": "bash",
                    "input": { "command": "printf 'ok\\n'" },
                })],
                "tool_use",
                NEAR_WINDOW_INPUT_TOKENS,
                0,
                0,
                OVERFLOWING_OUTPUT_TOKENS,
            )),
            anthropic_stream(anthropic_reply_events(&[], "refusal", 30, 0, 0, 5)),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Recovered after overflow refusal." })],
                "end_turn",
                30,
                0,
                0,
                10,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    post_overflow_refusal.run_to_reply();
    assert_eq!(
        post_overflow_refusal.result(),
        "Recovered after overflow refusal."
    );
    assert_eq!(
        post_overflow_refusal.events(),
        [
            "model", "tool", "overflow", "model", "retry", "model", "end"
        ]
    );
}

#[test]
fn openai_json_reply_avoids_usage_limit_false_positive_classifies_errors_extracts_refusal_and_validates_calls()
 {
    let quoted_text = format!("The error code {USAGE_LIMIT_CODE} is handled in model.rs.");
    let quoted_run = Run::start(vec![Answer::Json(json!({
        "status": "completed",
        "output": [{
            "type": "message",
            "id": "msg_q",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": quoted_text }],
        }],
        "usage": usage(),
    }))]);
    quoted_run.run_to_reply();
    assert_eq!(quoted_run.result(), quoted_text);

    let json_usage_limit = Run::start(vec![Answer::Json(json!({
        "status": "failed",
        "error": {
            "code": USAGE_LIMIT_CODE,
            "message": USAGE_LIMIT_MESSAGE,
        },
    }))]);
    let out = json_usage_limit.run();
    assert_eq!(out.status.code(), Some(USAGE_LIMIT_STATUS));
    assert_eq!(json_usage_limit.journal()[0]["reason"], "usage_limit");
    assert_eq!(
        json_usage_limit.journal()[0]["message"],
        USAGE_LIMIT_MESSAGE
    );

    let json_rejected_code = Run::start(vec![
        stream(&[call("c1", "printf 'big-payload\\n'")]),
        Answer::Json(json!({
            "status": "failed",
            "error": {
                "code": "context_length_exceeded",
                "message": "Context window exceeded.",
            },
        })),
        stream(&[message("Recovered from JSON rejection.")]),
    ]);
    json_rejected_code.run_to_reply();
    assert_eq!(
        json_rejected_code.result(),
        "Recovered from JSON rejection."
    );
    assert!(json_rejected_code.events().contains(&"rejected".to_owned()));

    let json_fatal = Run::start(vec![Answer::Json(json!({
        "status": "failed",
        "error": {
            "code": "invalid_api_key",
            "message": "Incorrect API key.",
        },
    }))]);
    let out = json_fatal.run();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(json_fatal.fake.requests().len(), 1);
    assert!(!json_fatal.events().contains(&"retry".to_owned()));

    let refusal_part_run = Run::start(vec![Answer::Json(json!({
        "status": "completed",
        "output": [{
            "type": "message",
            "id": "msg_ref",
            "role": "assistant",
            "content": [{ "type": "refusal", "refusal": "I cannot assist with that request." }],
        }],
        "usage": usage(),
    }))]);
    refusal_part_run.run_to_reply();
    assert_eq!(
        refusal_part_run.result(),
        "I cannot assist with that request."
    );
    assert_eq!(refusal_part_run.fake.requests().len(), 1);

    let sse_refusal_delta_run = Run::start(vec![Answer::Stream(vec![
        json!({ "type": "response.refusal.delta", "delta": "Cannot comply via SSE." }),
        json!({ "type": "response.completed", "response": { "usage": usage() } }),
    ])]);
    sse_refusal_delta_run.run_to_reply();
    assert_eq!(sse_refusal_delta_run.result(), "Cannot comply via SSE.");

    let malformed_calls_run = Run::start(vec![
        stream(&[json!({
            "type": "function_call",
            "id": "fc_bad1",
            "call_id": "",
            "name": "bash",
            "arguments": "{\"command\":\"touch bad\"}",
        })]),
        Answer::Json(json!({
            "status": "completed",
            "output": [{
                "type": "function_call",
                "id": "fc_bad2",
                "call_id": "c_bad2",
                "name": "bash",
                "arguments": "{\"command\":\"unterminated",
            }],
            "usage": usage(),
        })),
        stream(&[message("Valid after malformed OpenAI calls.")]),
    ]);
    malformed_calls_run.run_to_reply();
    assert_eq!(
        malformed_calls_run.result(),
        "Valid after malformed OpenAI calls."
    );
    assert!(!malformed_calls_run.workdir.join("bad").exists());
    let malformed_inputs = malformed_calls_run.inputs();
    assert_eq!(malformed_inputs.len(), 3);
    assert_eq!(malformed_inputs[2][2]["call_id"], "c_bad2");
    assert!(
        output(&malformed_inputs[2][2]).starts_with("[agent] the arguments were not accepted:")
    );
    assert_eq!(
        malformed_calls_run.events(),
        ["model", "retry", "model", "model", "end"]
    );
}

#[test]
fn openrouter_json_and_sse_validate_error_finish_reason_and_malformed_tool_call_arguments() {
    let or_usage = json!({
        "prompt_tokens": 20,
        "completion_tokens": 10,
    });
    let json_finish_error = Answer::Json(json!({
        "choices": [{
            "finish_reason": "error",
            "message": { "role": "assistant", "content": "" },
        }],
        "usage": or_usage,
    }));
    let json_missing_id = Answer::Json(json!({
        "choices": [{
            "finish_reason": "tool_calls",
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "",
                    "type": "function",
                    "function": { "name": "bash", "arguments": "{\"command\":\"echo x\"}" },
                }],
            },
        }],
        "usage": or_usage,
    }));
    let json_bad_args = Answer::Json(json!({
        "choices": [{
            "finish_reason": "tool_calls",
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_bad_json",
                    "type": "function",
                    "function": { "name": "bash", "arguments": "{\"command\":\"cut" },
                }],
            },
        }],
        "usage": or_usage,
    }));
    let sse_bad_args = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-bad-args",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_bad_sse",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "[1,2,3]" },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-bad-args",
                "choices": [],
                "usage": or_usage,
            }),
        ],
        &[],
        true,
    ));
    let json_ok = Answer::Json(json!({
        "choices": [{
            "finish_reason": "stop",
            "message": { "role": "assistant", "content": "OpenRouter validated." },
        }],
        "usage": or_usage,
    }));
    let run = start_openrouter(
        vec![
            json_finish_error,
            json_missing_id,
            json_bad_args,
            sse_bad_args,
            json_ok,
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "OpenRouter validated.");
    let final_messages = run.fake.requests()[4].json()["messages"]
        .as_array()
        .expect("openrouter messages")
        .clone();
    assert_eq!(final_messages[3]["tool_call_id"], "call_bad_json");
    assert!(
        final_messages[3]["content"]
            .as_str()
            .expect("json bad args feedback")
            .starts_with("[agent] the arguments were not accepted:")
    );
    assert_eq!(final_messages[5]["tool_call_id"], "call_bad_sse");
    assert!(
        final_messages[5]["content"]
            .as_str()
            .expect("sse bad args feedback")
            .starts_with("[agent] the arguments were not accepted:")
    );
    assert_eq!(
        run.events(),
        [
            "model", "retry", "model", "retry", "model", "model", "model", "end"
        ]
    );
}

#[test]
fn unexpected_content_type_and_incomplete_terminal_sse_frames_are_bounded_protocol_retries() {
    let omitted_ct_sse = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({ "type": "response.output_item.done", "item": message("No Content-Type ok.") }),
        json!({ "type": "response.completed", "response": { "usage": usage() } }),
    );
    let omitted_ct_run = Run::start(vec![Answer::Custom {
        status: 200,
        headers: Vec::new(),
        body: omitted_ct_sse,
    }]);
    omitted_ct_run.run_to_reply();
    assert_eq!(omitted_ct_run.result(), "No Content-Type ok.");

    let html = || Answer::Custom {
        status: 200,
        headers: vec![("Content-Type".to_owned(), "text/html".to_owned())],
        body: "<html><body>gateway splash</body></html>".to_owned(),
    };
    let openai_html = Run::start(vec![html(), html()]);
    openai_html.config_set("retries", json!(1));
    let out = openai_html.run();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(openai_html.fake.requests().len(), 2);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("content-type"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let anthropic_no_delta = || {
        anthropic_stream(vec![
            json!({
                "type": "message_start",
                "message": { "id": "msg_1", "type": "message", "role": "assistant", "content": [], "usage": { "input_tokens": 10, "output_tokens": 1 } },
            }),
            json!({ "type": "message_stop" }),
        ])
    };
    let anthropic_proto = start_anthropic(
        vec![anthropic_no_delta(), anthropic_no_delta()],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    anthropic_proto.config_set("retries", json!(1));
    let out = anthropic_proto.run();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(anthropic_proto.fake.requests().len(), 2);
    assert_eq!(anthropic_proto.events(), ["model", "retry", "model", "end"]);

    let openrouter_done_no_finish = || {
        Answer::RawStream(openrouter_sse(
            &[json!({
                "id": "gen-nofin",
                "choices": [{ "index": 0, "delta": { "content": "partial" }, "finish_reason": null }],
            })],
            &[],
            true,
        ))
    };
    let openrouter_proto = start_openrouter(
        vec![openrouter_done_no_finish(), openrouter_done_no_finish()],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    openrouter_proto.config_set("retries", json!(1));
    let out = openrouter_proto.run();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(openrouter_proto.fake.requests().len(), 2);
    assert_eq!(openrouter_proto.events(), ["retry", "end"]);
}

#[test]
fn retry_after_header_is_honored_and_capped_by_model_call_seconds_max() {
    let run = Run::start_with(
        vec![
            Answer::Custom {
                status: 429,
                headers: vec![
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                    ("Retry-After".to_owned(), "999".to_owned()),
                ],
                body: r#"{"error":{"message":"rate limited"}}"#.to_owned(),
            },
            stream(&[message("After Retry-After.")]),
        ],
        LOGIN_LIFETIME_SECONDS,
        1,
    );
    let started = Instant::now();
    run.run_to_reply();
    let elapsed = started.elapsed();
    assert_eq!(run.result(), "After Retry-After.");
    assert!(
        elapsed >= Duration::from_millis(900),
        "expected Retry-After wait of ~1s, got {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "expected Retry-After to be capped by model_call_seconds_max=1s, got {elapsed:?}"
    );
}

#[test]
fn resume_reconciles_reused_tool_call_id_across_turns_across_providers() {
    let openai = Run::start(vec![
        stream(&[call("call_0", "printf 'first\\n'")]),
        stream(&[call("call_0", WAITING_COMMAND)]),
        stream(&[message("OpenAI resumed reused id.")]),
    ]);
    let mut child = openai.agent().spawn().expect("spawn openai");
    let proc_path = openai.wait_for_started();
    child.kill().expect("kill openai");
    child.wait().expect("wait openai");
    openai.release(&proc_path);
    openai.run_to_reply();
    assert_eq!(openai.result(), "OpenAI resumed reused id.");
    let inputs = openai.inputs();
    assert_eq!(inputs.len(), 3);
    assert_eq!(inputs[2].len(), 5);
    assert_eq!(inputs[2][4]["call_id"], "call_0");
    assert!(output(&inputs[2][4]).contains("the agent process stopped before this call finished"));

    let anthropic = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({
                    "type": "tool_use",
                    "id": "toolu_dup",
                    "name": "bash",
                    "input": { "command": "printf 'first\\n'" },
                })],
                "tool_use",
                20,
                0,
                0,
                10,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({
                    "type": "tool_use",
                    "id": "toolu_dup",
                    "name": "bash",
                    "input": { "command": WAITING_COMMAND },
                })],
                "tool_use",
                25,
                0,
                0,
                10,
            )),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Anthropic resumed reused id." })],
                "end_turn",
                30,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let mut child = anthropic.agent().spawn().expect("spawn anthropic");
    let proc_path = anthropic.wait_for_started();
    child.kill().expect("kill anthropic");
    child.wait().expect("wait anthropic");
    anthropic.release(&proc_path);
    anthropic.run_to_reply();
    assert_eq!(anthropic.result(), "Anthropic resumed reused id.");
    let ant_third_messages = anthropic.fake.requests()[2].json()["messages"]
        .as_array()
        .expect("anthropic messages")
        .clone();
    assert_eq!(ant_third_messages.len(), 5);
    assert_eq!(
        ant_third_messages[4]["content"][0]["tool_use_id"],
        "toolu_dup"
    );
    assert!(
        ant_third_messages[4]["content"][0]["content"]
            .as_str()
            .expect("anthropic lost output")
            .contains("the agent process stopped before this call finished")
    );

    let openrouter = start_openrouter(
        vec![
            openrouter_tool_call_reply("call_0", "printf 'first\\n'"),
            openrouter_tool_call_reply("call_0", WAITING_COMMAND),
            openrouter_text_reply("OpenRouter resumed reused id.", 30, Some(0), 5),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let mut child = openrouter.agent().spawn().expect("spawn openrouter");
    let proc_path = openrouter.wait_for_started();
    child.kill().expect("kill openrouter");
    child.wait().expect("wait openrouter");
    openrouter.release(&proc_path);
    openrouter.run_to_reply();
    assert_eq!(openrouter.result(), "OpenRouter resumed reused id.");
    let third_messages = openrouter.fake.requests()[2].json()["messages"]
        .as_array()
        .expect("openrouter messages")
        .clone();
    assert_eq!(third_messages.len(), 6);
    assert_eq!(third_messages[5]["role"], "tool");
    assert_eq!(third_messages[5]["tool_call_id"], "call_0");
    assert!(
        third_messages[5]["content"]
            .as_str()
            .expect("tool content")
            .contains("the agent process stopped before this call finished")
    );
}

#[test]
fn proactive_oauth_refresh_falls_back_to_unexpired_token_and_preserves_omitted_refresh_token() {
    let fallback_run = Run::start_expiring(
        vec![
            Answer::Status(503, json!({ "error": "auth_outage" })),
            stream(&[message("Used unexpired access token.")]),
        ],
        200,
    );
    fallback_run.run_to_reply();
    assert_eq!(fallback_run.result(), "Used unexpired access token.");
    let requests = fallback_run.fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/api/accounts/oauth/token");
    assert_eq!(requests[1].path, "/responses");
    assert_eq!(requests[1].header("authorization"), "Bearer access-current");
    assert_eq!(fallback_run.events(), ["model", "end"]);

    let omitted_refresh_run = Run::start_expiring(
        vec![
            Answer::Status(
                200,
                json!({ "access_token": "access-rotated", "expires_in": 7200 }),
            ),
            stream(&[message("Kept existing refresh token.")]),
        ],
        0,
    );
    omitted_refresh_run.run_to_reply();
    assert_eq!(omitted_refresh_run.result(), "Kept existing refresh token.");
    let saved_login: Value = serde_json::from_slice(
        &std::fs::read(omitted_refresh_run.root.join("auth.json")).expect("read auth.json"),
    )
    .expect("parse auth.json");
    assert_eq!(saved_login["access_token"], "access-rotated");
    assert_eq!(saved_login["refresh_token"], "refresh-current");
}

#[test]
fn model_call_seconds_max_overflow_does_not_panic_ureq() {
    let run = Run::start_with(
        vec![stream(&[message("Huge model timeout ok.")])],
        LOGIN_LIFETIME_SECONDS,
        u64::MAX,
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Huge model timeout ok.");
    assert_eq!(run.fake.requests().len(), 1);
}

#[test]
fn non_utf8_error_and_json_bodies_do_not_loop_as_connection_retries() {
    let sentinel = || Answer::Status(401, json!({ "error": "sentinel_retry_detected" }));
    let non_utf8_html_401 = || Answer::CustomBytes {
        status: 401,
        headers: vec![("Content-Type".to_owned(), "text/html".to_owned())],
        body: b"<html>Unauthorized \xff</html>".to_vec(),
    };
    let non_utf8_json_401 = || Answer::CustomBytes {
        status: 401,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: b"{\"error\":\"bad key \xff\"}".to_vec(),
    };
    let non_utf8_json_402 = || Answer::CustomBytes {
        status: 402,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: b"{\"error\":{\"message\":\"credits \xff exhausted\"}}".to_vec(),
    };
    let non_utf8_200_json = || Answer::CustomBytes {
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: b"\xff\xfe not valid json".to_vec(),
    };

    for provider_setup in ["openai", "anthropic", "openrouter"] {
        let make_run = |answers: Vec<Answer>| match provider_setup {
            "openai" => Run::start(answers),
            "anthropic" => start_anthropic(answers, json!({ "api_key": "sk-ant-api03-fixture" })),
            "openrouter" => start_openrouter(answers, json!({ "api_key": "sk-or-v1-fixture" })),
            _ => unreachable!(),
        };

        let html_401 = make_run(vec![non_utf8_html_401(), sentinel()]);
        let out = html_401.run();
        assert_eq!(out.status.code(), Some(1), "{provider_setup} html 401");
        assert_eq!(
            html_401.fake.requests().len(),
            1,
            "{provider_setup} html 401 must not retry"
        );
        assert!(
            !html_401.events().contains(&"retry".to_owned()),
            "{provider_setup} html 401 retried"
        );

        let json_401 = make_run(vec![non_utf8_json_401(), sentinel()]);
        let out = json_401.run();
        assert_eq!(out.status.code(), Some(1), "{provider_setup} json 401");
        assert_eq!(
            json_401.fake.requests().len(),
            1,
            "{provider_setup} json 401 must not retry"
        );

        let json_402 = make_run(vec![non_utf8_json_402(), sentinel()]);
        let out = json_402.run();
        assert_eq!(
            out.status.code(),
            Some(USAGE_LIMIT_STATUS),
            "{provider_setup} json 402 stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            json_402.fake.requests().len(),
            1,
            "{provider_setup} json 402 must not retry"
        );

        let bad_200 = make_run(vec![non_utf8_200_json(), non_utf8_200_json(), sentinel()]);
        bad_200.config_set("retries", json!(1));
        let out = bad_200.run();
        assert_eq!(out.status.code(), Some(1), "{provider_setup} 200 non-utf8");
        assert_eq!(
            bad_200.fake.requests().len(),
            2,
            "{provider_setup} 200 non-utf8 must obey bounded retries"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("gave up after 1 retries"),
            "{provider_setup} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let bad_oauth = Run::start_expiring(
        vec![
            Answer::CustomBytes {
                status: 200,
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body: b"\xff\xfe bad oauth".to_vec(),
            },
            sentinel(),
        ],
        0,
    );
    let out = bad_oauth.run();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(bad_oauth.fake.requests().len(), 1);
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("did not answer with access_token, refresh_token and expires_in"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn oauth_refresh_200_with_invalid_utf8_in_refresh_token_fails_fatally_and_preserves_auth_json() {
    let sentinel = Answer::Status(401, json!({ "error": "sentinel_retry_detected" }));
    let corrupt_refresh = Answer::CustomBytes {
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: b"{\"access_token\":\"access-new\",\"refresh_token\":\"refresh-\xff-corrupt\",\"expires_in\":7200}"
            .to_vec(),
    };
    let run = Run::start_expiring(vec![corrupt_refresh, sentinel], 0);
    let auth_path = run.root.join("auth.json");
    let auth_before = std::fs::read(&auth_path).expect("read auth before");
    let out = run.run();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(run.fake.requests().len(), 1);
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("did not answer with access_token, refresh_token and expires_in"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read(&auth_path).expect("read auth after"),
        auth_before,
        "auth.json must not be overwritten with a corrupted refresh_token"
    );
}

#[test]
fn http_200_json_reply_with_invalid_utf8_in_bash_tool_args_is_rejected_without_executing() {
    let sentinel = || Answer::Status(401, json!({ "error": "sentinel_retry_detected" }));
    let json_headers = || vec![("Content-Type".to_owned(), "application/json".to_owned())];

    let openai_body = b"{\"status\":\"completed\",\"output\":[{\"type\":\"function_call\",\"id\":\"fc_1\",\"call_id\":\"c1\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"touch mangled_ran; echo \xff\\\"}\"}],\"usage\":{\"input_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":0},\"output_tokens\":5}}".to_vec();
    let anthropic_body = b"{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"bash\",\"input\":{\"command\":\"touch mangled_ran; echo \xff\"}}],\"stop_reason\":\"tool_use\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}".to_vec();
    let openrouter_body = b"{\"choices\":[{\"finish_reason\":\"tool_calls\",\"message\":{\"role\":\"assistant\",\"content\":null,\"tool_calls\":[{\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"touch mangled_ran; echo \xff\\\"}\"}}]}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}".to_vec();

    for (provider_setup, body) in [
        ("openai", openai_body),
        ("anthropic", anthropic_body),
        ("openrouter", openrouter_body),
    ] {
        let answer = || Answer::CustomBytes {
            status: 200,
            headers: json_headers(),
            body: body.clone(),
        };
        let run = match provider_setup {
            "openai" => Run::start(vec![answer(), answer(), sentinel()]),
            "anthropic" => start_anthropic(
                vec![answer(), answer(), sentinel()],
                json!({ "api_key": "sk-ant-api03-fixture" }),
            ),
            "openrouter" => start_openrouter(
                vec![answer(), answer(), sentinel()],
                json!({ "api_key": "sk-or-v1-fixture" }),
            ),
            _ => unreachable!(),
        };
        run.config_set("retries", json!(1));
        let out = run.run();
        assert_eq!(out.status.code(), Some(1), "{provider_setup} must fail");
        assert_eq!(
            run.fake.requests().len(),
            2,
            "{provider_setup} must stop after 1 bounded retry"
        );
        assert!(
            !run.workdir.join("mangled_ran").exists(),
            "{provider_setup} must not execute mangled bash command from non-UTF-8 200 JSON"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("gave up after 1 retries") && stderr.contains("not UTF-8"),
            "{provider_setup} stderr={stderr}"
        );
    }
}

#[test]
fn anthropic_and_openai_sse_flush_unflushed_terminal_events_and_preserve_multiline_newlines() {
    let sentinel = || Answer::Status(401, json!({ "error": "sentinel_retry_detected" }));

    let ant_events = anthropic_reply_events(
        &[json!({ "type": "text", "text": "Anthropic EOF ok." })],
        "end_turn",
        20,
        0,
        0,
        5,
    );
    let mut ant_raw = String::new();
    for (idx, event) in ant_events.iter().enumerate() {
        let name = event["type"].as_str().expect("event type");
        if idx + 1 == ant_events.len() {
            ant_raw.push_str(&format!("event: {name}\ndata: {event}\n"));
        } else {
            ant_raw.push_str(&format!("event: {name}\ndata: {event}\n\n"));
        }
    }
    let ant_eof_ok = start_anthropic(
        vec![Answer::RawStream(ant_raw), sentinel()],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    ant_eof_ok.run_to_reply();
    assert_eq!(ant_eof_ok.result(), "Anthropic EOF ok.");
    assert_eq!(ant_eof_ok.fake.requests().len(), 1);

    let ant_eof_fatal = start_anthropic(
        vec![
            Answer::RawStream(
                "data: {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"eof auth fail\"}}\n"
                    .to_owned(),
            ),
            sentinel(),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let out = ant_eof_fatal.run();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(ant_eof_fatal.fake.requests().len(), 1);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("eof auth fail"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let ant_truncated = start_anthropic(
        vec![
            Answer::RawStream("data: {\"type\":\"message_stop".to_owned()),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Recovered from truncated ant." })],
                "end_turn",
                10,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    ant_truncated.config_set("retries", json!(0));
    ant_truncated.run_to_reply();
    assert_eq!(ant_truncated.result(), "Recovered from truncated ant.");
    assert_eq!(ant_truncated.fake.requests().len(), 2);

    let oai_completed_eof = format!(
        "data: {}\n\ndata: {}\n",
        json!({ "type": "response.output_item.done", "item": message("OpenAI EOF ok.") }),
        json!({ "type": "response.completed", "response": { "usage": usage() } }),
    );
    let oai_eof_ok = Run::start(vec![Answer::RawStream(oai_completed_eof), sentinel()]);
    oai_eof_ok.run_to_reply();
    assert_eq!(oai_eof_ok.result(), "OpenAI EOF ok.");
    assert_eq!(oai_eof_ok.fake.requests().len(), 1);

    let oai_limit_eof = format!(
        "data: {}\n",
        json!({
            "type": "response.failed",
            "response": { "error": { "code": USAGE_LIMIT_CODE, "message": "OpenAI EOF limit." } },
        }),
    );
    let oai_eof_limit = Run::start(vec![Answer::RawStream(oai_limit_eof), sentinel()]);
    let out = oai_eof_limit.run();
    assert_eq!(out.status.code(), Some(USAGE_LIMIT_STATUS));
    assert_eq!(oai_eof_limit.fake.requests().len(), 1);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("OpenAI EOF limit."),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let oai_truncated = Run::start(vec![
        Answer::RawStream("data: {\"type\":\"response.completed\",\"respo".to_owned()),
        stream(&[message("Recovered from truncated oai.")]),
    ]);
    oai_truncated.config_set("retries", json!(0));
    oai_truncated.run_to_reply();
    assert_eq!(oai_truncated.result(), "Recovered from truncated oai.");
    assert_eq!(oai_truncated.fake.requests().len(), 2);

    let oai_multiline = Run::start(vec![
        Answer::RawStream("data: 1\ndata: 2\n\n".to_owned()),
        sentinel(),
    ]);
    oai_multiline.config_set("retries", json!(0));
    let out = oai_multiline.run();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(oai_multiline.fake.requests().len(), 1);
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("a stream event was not JSON"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn openai_and_openrouter_non_200_usage_limit_handles_402_and_nested_response_errors() {
    let oai_402 = Run::start(vec![Answer::Status(
        402,
        json!({ "error": { "message": "Payment required on gateway." } }),
    )]);
    let out = oai_402.run();
    assert_eq!(out.status.code(), Some(USAGE_LIMIT_STATUS));
    assert_eq!(oai_402.fake.requests().len(), 1);
    assert_eq!(oai_402.journal()[0]["reason"], "usage_limit");
    assert_eq!(
        oai_402.journal()[0]["message"],
        "Payment required on gateway."
    );

    for status in [429, 400] {
        let nested = Run::start(vec![Answer::Status(
            status,
            json!({
                "response": {
                    "error": {
                        "code": USAGE_LIMIT_CODE,
                        "message": format!("Nested {status} limit."),
                    },
                },
            }),
        )]);
        let out = nested.run();
        assert_eq!(
            out.status.code(),
            Some(USAGE_LIMIT_STATUS),
            "status {status} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(nested.fake.requests().len(), 1);
        assert_eq!(nested.journal()[0]["reason"], "usage_limit");
        assert_eq!(
            nested.journal()[0]["message"],
            format!("Nested {status} limit.")
        );
    }

    for (status, code_val) in [(400, json!(402)), (502, json!("402"))] {
        let or_embedded = start_openrouter(
            vec![Answer::Status(
                status,
                json!({ "error": { "code": code_val, "message": "OpenRouter nested 402." } }),
            )],
            json!({ "api_key": "sk-or-v1-fixture" }),
        );
        let out = or_embedded.run();
        assert_eq!(
            out.status.code(),
            Some(USAGE_LIMIT_STATUS),
            "openrouter status {status} code {code_val} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(or_embedded.fake.requests().len(), 1);
        assert_eq!(or_embedded.journal()[0]["reason"], "usage_limit");
        assert_eq!(
            or_embedded.journal()[0]["message"],
            "OpenRouter nested 402."
        );
    }
}

#[test]
fn openrouter_json_reply_normalizes_non_assistant_role_for_text_and_tool_calls() {
    let or_usage = json!({
        "prompt_tokens": 20,
        "completion_tokens": 10,
    });
    let tool_reply = Answer::Json(json!({
        "choices": [{
            "finish_reason": "tool_calls",
            "message": {
                "role": "model",
                "content": null,
                "tool_calls": [{
                    "id": "call_model_role",
                    "type": "function",
                    "function": { "name": "bash", "arguments": "{\"command\":\"printf 'from-model-role\\\\n'\"}" },
                }],
            },
        }],
        "usage": or_usage,
    }));
    let text_reply = Answer::Json(json!({
        "choices": [{
            "finish_reason": "stop",
            "message": {
                "role": "model",
                "content": "Gemini via OpenRouter.",
            },
        }],
        "usage": or_usage,
    }));
    let run = start_openrouter(
        vec![tool_reply, text_reply],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Gemini via OpenRouter.");
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 2);
    let second_messages = requests[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second_messages[2]["role"], "assistant");
    assert_eq!(second_messages[2]["tool_calls"][0]["id"], "call_model_role");
    assert_eq!(second_messages[3]["role"], "tool");
    assert!(
        second_messages[3]["content"]
            .as_str()
            .expect("tool output")
            .starts_with("from-model-role\n[exit 0, ")
    );
}
