use super::*;

#[test]
fn openrouter_api_key_runs_tools_preserves_reasoning_and_counts_usage() {
    let turn1 = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "reasoning": "Let me ",
                        "reasoning_content": "Check ",
                        "reasoning_details": [{
                            "type": "reasoning.text",
                            "text": "Step 1. ",
                            "format": "unknown",
                            "index": 0,
                        }],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "reasoning": "run bash.",
                        "reasoning_content": "output.",
                        "reasoning_details": [
                            {
                                "type": "reasoning.text",
                                "text": "Step 2.",
                                "signature": "sig-or-1",
                                "format": "unknown",
                                "index": 0,
                            },
                            {
                                "type": "reasoning.encrypted",
                                "data": "enc-blob",
                                "id": "rs_1",
                                "format": "openai-responses-v1",
                                "index": 1,
                            },
                        ],
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_or_1",
                            "type": "function",
                            "function": { "name": "ba", "arguments": "{\"command\":" },
                        }],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": { "name": "sh", "arguments": "\"printf 'hello\\\\n'\"}" },
                        }],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                "usage": null,
            }),
            json!({
                "id": "gen-1",
                "object": "chat.completion.chunk",
                "choices": [],
                "usage": {
                    "prompt_tokens": 200,
                    "prompt_tokens_details": { "cached_tokens": 120 },
                    "completion_tokens": 40,
                },
            }),
        ],
        &["OPENROUTER PROCESSING"],
        true,
    ));
    let turn2 = openrouter_text_reply("Counted.", 230, None, 15);
    let run = start_openrouter(vec![turn1, turn2], json!({ "api_key": "sk-or-v1-fixture" }));
    let ro_dir = run.root.join("ro-openrouter-auth");
    std::fs::create_dir_all(&ro_dir).expect("create ro dir");
    let ro_file = ro_dir.join("openrouter.json");
    std::fs::write(&ro_file, r#"{"api_key":"sk-or-v1-fixture"}"#).expect("write ro auth");
    run.config_set("auth_file", json!(ro_file));
    std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o500)).expect("chmod 500");
    let output = run.run();
    std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700)).expect("chmod 700");
    assert!(
        output.status.success(),
        "agent failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(run.result(), "Counted.");
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/chat/completions");
    assert_eq!(
        requests[0].header("authorization"),
        "Bearer sk-or-v1-fixture"
    );
    let first_body = requests[0].json();
    assert_eq!(first_body["model"], "deepseek/deepseek-v1.4-flash-1017");
    assert_eq!(first_body["stream"], true);
    assert_eq!(
        first_body["stream_options"],
        json!({ "include_usage": true })
    );
    assert_eq!(first_body["reasoning"], json!({ "effort": "high" }));
    assert_eq!(first_body["parallel_tool_calls"], false);
    assert!(first_body.get("max_tokens").is_none());
    assert_eq!(first_body["tools"][0]["type"], "function");
    assert_eq!(first_body["tools"][0]["function"]["name"], "bash");
    assert_eq!(
        first_body["messages"],
        json!([
            { "role": "system", "content": PROMPT },
            openrouter_user(TASK),
        ])
    );
    let second_messages = requests[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(second_messages.len(), 4);
    assert_eq!(
        second_messages[0],
        json!({ "role": "system", "content": PROMPT })
    );
    assert_eq!(second_messages[1], openrouter_user(TASK));
    assert_eq!(
        second_messages[2],
        json!({
            "role": "assistant",
            "content": null,
            "reasoning": "Let me run bash.",
            "reasoning_content": "Check output.",
            "reasoning_details": [
                {
                    "type": "reasoning.text",
                    "text": "Step 1. Step 2.",
                    "signature": "sig-or-1",
                    "format": "unknown",
                    "index": 0,
                },
                {
                    "type": "reasoning.encrypted",
                    "data": "enc-blob",
                    "id": "rs_1",
                    "format": "openai-responses-v1",
                    "index": 1,
                },
            ],
            "tool_calls": [{
                "id": "call_or_1",
                "type": "function",
                "function": {
                    "name": "bash",
                    "arguments": "{\"command\":\"printf 'hello\\\\n'\"}",
                },
            }],
        })
    );
    assert_eq!(second_messages[3]["role"], "tool");
    assert_eq!(second_messages[3]["tool_call_id"], "call_or_1");
    assert!(
        second_messages[3]["content"]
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
    assert_eq!(journal[2]["cached_input_tokens"], 0);
    assert_eq!(journal[2]["output_tokens"], 15);
    let mut printed = output.stdout;
    printed.extend(output.stderr);
    printed.extend(std::fs::read(run.session.join("journal.jsonl")).expect("journal"));
    let printed = String::from_utf8(printed).expect("UTF-8");
    assert!(!printed.contains("sk-or-v1-fixture"));
}

#[test]
fn openrouter_reasoning_effort_off_and_max_output_tokens() {
    for effort in ["none", "off"] {
        let run = start_openrouter(
            vec![openrouter_text_reply("Done.", 20, Some(0), 5)],
            json!({ "api_key": "sk-or-v1-fixture" }),
        );
        run.config_set("reasoning_effort", json!(effort));
        run.config_set("max_output_tokens", json!(8192));
        run.run_to_reply();
        let body = run.fake.requests()[0].json();
        assert_eq!(body["reasoning"], json!({ "effort": "none" }));
        assert_eq!(body["max_tokens"], 8192);
    }
}

#[test]
fn openrouter_error_classification_retries_rejections_and_usage_limit_402() {
    let limited = start_openrouter(
        vec![Answer::Status(
            402,
            json!({ "error": { "code": 402, "message": "Insufficient credits." } }),
        )],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = limited.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Insufficient credits."),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(limited.fake.requests().len(), 1);
    let journal = limited.journal();
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "usage_limit");

    let sse_error_chunk = openrouter_sse(
        &[json!({ "error": { "code": 502, "message": "Provider returned error" } })],
        &[],
        false,
    );
    let dropped_stream = openrouter_sse(
        &[json!({
            "id": "gen-drop",
            "choices": [{ "index": 0, "delta": { "content": "half" }, "finish_reason": null }],
        })],
        &[],
        false,
    );
    let retried = start_openrouter(
        vec![
            Answer::Status(429, json!({ "error": { "message": "Rate limited" } })),
            Answer::Status(503, json!({ "error": { "message": "Upstream down" } })),
            Answer::RawStream(sse_error_chunk),
            Answer::RawStream(dropped_stream),
            openrouter_text_reply("Recovered.", 25, Some(5), 7),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    retried.run_to_reply();
    assert_eq!(retried.result(), "Recovered.");
    assert_eq!(
        retried.events(),
        ["retry", "retry", "retry", "retry", "model", "end"]
    );

    let stalled = Run::start_with(
        vec![
            Answer::RawStall(openrouter_sse(
                &[json!({
                    "id": "gen-stall",
                    "choices": [{ "index": 0, "delta": { "content": "slow" }, "finish_reason": null }],
                })],
                &[],
                false,
            )),
            openrouter_text_reply("After stall.", 20, Some(0), 5),
        ],
        LOGIN_LIFETIME_SECONDS,
        1,
    );
    let path = stalled.session.join("config.json");
    let mut cfg: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
    cfg["provider"] = json!("openrouter");
    std::fs::write(&path, cfg.to_string()).expect("write");
    std::fs::write(
        stalled.root.join("auth.json"),
        r#"{"api_key":"sk-or-v1-fixture"}"#,
    )
    .expect("write auth");
    stalled.run_to_reply();
    assert_eq!(stalled.result(), "After stall.");
    assert_eq!(stalled.events(), ["retry", "model", "end"]);

    for status in [400, 422] {
        let rejected = start_openrouter(
            vec![
                Answer::RawStream(openrouter_sse(
                    &[
                        json!({
                            "id": "gen-1",
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_1",
                                        "type": "function",
                                        "function": { "name": "bash", "arguments": "{\"command\":\"echo hi\"}" },
                                    }],
                                },
                                "finish_reason": null,
                            }],
                        }),
                        json!({
                            "id": "gen-1",
                            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                        }),
                        json!({
                            "id": "gen-1",
                            "choices": [],
                            "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
                        }),
                    ],
                    &[],
                    true,
                )),
                Answer::Status(
                    status,
                    json!({ "error": { "message": format!("bad {status}") } }),
                ),
                openrouter_text_reply("Fresh again.", 20, Some(0), 5),
            ],
            json!({ "api_key": "sk-or-v1-fixture" }),
        );
        rejected.run_to_reply();
        assert_eq!(rejected.result(), "Fresh again.");
        assert!(rejected.events().contains(&"rejected".to_owned()));
    }

    let sse_rejected = start_openrouter(
        vec![Answer::RawStream(openrouter_sse(
            &[json!({
                "error": {
                    "type": "invalid_request_error",
                    "message": "bad stream request",
                }
            })],
            &[],
            false,
        ))],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = sse_rejected.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(sse_rejected.fake.requests().len(), 1);
    assert!(String::from_utf8_lossy(&output.stderr).contains("the model API rejected the request"));

    let missing_usage = start_openrouter(
        vec![Answer::RawStream(openrouter_sse(
            &[json!({
                "id": "gen-no-usage",
                "choices": [{ "index": 0, "delta": { "content": "Hi" }, "finish_reason": "stop" }],
            })],
            &[],
            true,
        ))],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = missing_usage.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(missing_usage.fake.requests().len(), 1);

    for status in [401, 403] {
        let unauthorized = start_openrouter(
            vec![Answer::Status(
                status,
                json!({ "error": { "message": "Invalid API key" } }),
            )],
            json!({ "api_key": "sk-or-v1-bad" }),
        );
        let output = unauthorized.run();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(unauthorized.fake.requests().len(), 1);
    }

    let expired = start_openrouter(
        vec![],
        json!({ "api_key": "sk-or-v1-old", "expires_at": 1 }),
    );
    let output = expired.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(expired.fake.requests().is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("has expired"));

    let bad_key = start_openrouter(vec![], json!({ "api_key": "sk-or-v1-bad\n" }));
    let output = bad_key.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(bad_key.fake.requests().is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("has no valid non-empty string api_key")
    );
}

#[test]
fn openrouter_truncated_reply_drops_incomplete_tool_call_and_continues() {
    let truncated = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-cut",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "content": "Partial answer.",
                        "tool_calls": [
                            {
                                "index": 0,
                                "id": "call_good",
                                "type": "function",
                                "function": { "name": "bash", "arguments": "{\"command\":\"touch ran_good\"}" },
                            },
                            {
                                "index": 1,
                                "id": "call_cut",
                                "type": "function",
                                "function": { "name": "bash", "arguments": "{\"command\":\"touch ran_bad" },
                            },
                        ],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-cut",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "length" }],
            }),
            json!({
                "id": "gen-cut",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 50 },
            }),
        ],
        &[],
        true,
    ));
    let only_cut_tool = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-cut-2",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "reasoning": "Thinking...",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_cut_2",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "{\"command\":\"touch never" },
                        }],
                    },
                    "finish_reason": "length",
                }],
            }),
            json!({
                "id": "gen-cut-2",
                "choices": [],
                "usage": { "prompt_tokens": 30, "completion_tokens": 20 },
            }),
        ],
        &[],
        true,
    ));
    let run = start_openrouter(
        vec![
            truncated,
            only_cut_tool,
            openrouter_text_reply("Finished.", 40, Some(10), 10),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Finished.");
    assert!(run.workdir.join("ran_good").exists());
    assert!(!run.workdir.join("ran_bad").exists());
    assert!(!run.workdir.join("never").exists());
    let second = run.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(
        second[2],
        json!({
            "role": "assistant",
            "content": "Partial answer.",
            "tool_calls": [{
                "id": "call_good",
                "type": "function",
                "function": { "name": "bash", "arguments": "{\"command\":\"touch ran_good\"}" },
            }],
        })
    );
    assert_eq!(second[3]["role"], "tool");
    assert_eq!(second[3]["tool_call_id"], "call_good");
    assert_eq!(
        second[4],
        openrouter_user("[agent] the model's reply was cut off: {\"reason\":\"length\"}")
    );
    let third = run.fake.requests()[2].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(third.len(), 6);
    assert_eq!(
        third[4],
        openrouter_user("[agent] the model's reply was cut off: {\"reason\":\"length\"}")
    );
    assert_eq!(
        third[5],
        openrouter_user("[agent] the model's reply was cut off: {\"reason\":\"length\"}")
    );
    let journal = run.journal();
    assert_eq!(journal[0]["incomplete"], json!({ "reason": "length" }));
}

#[test]
fn empty_and_cut_off_nothing_kept_replies_are_bounded_across_providers() {
    let openai_reasoning_only = Run::start(vec![
        stream(&[reasoning()]),
        stream(&[message("Recovered OpenAI.")]),
    ]);
    openai_reasoning_only.run_to_reply();
    assert_eq!(openai_reasoning_only.result(), "Recovered OpenAI.");
    let inputs = openai_reasoning_only.inputs();
    assert_eq!(inputs.len(), 2);
    assert!(inputs[1].iter().all(|item| item["type"] != "reasoning"));
    assert!(
        inputs[1]
            .iter()
            .any(|item| text(item).contains("no text or tool call"))
    );

    let details = json!({ "reason": "max_output_tokens" });
    let openai_exhausted = Run::start(vec![
        cut_off(&[reasoning()], &details),
        cut_off(&[reasoning()], &details),
        cut_off(&[reasoning()], &details),
    ]);
    openai_exhausted.config_set("retries", json!(2));
    let output = openai_exhausted.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(!openai_exhausted.session.join("result.md").exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 2 retries"), "{stderr}");
    assert!(stderr.contains("max_output_tokens"), "{stderr}");
    assert_eq!(openai_exhausted.fake.requests().len(), 3);

    let openrouter_empty_length = || {
        Answer::RawStream(openrouter_sse(
            &[
                json!({
                    "id": "gen-loop",
                    "choices": [{
                        "index": 0,
                        "delta": { "role": "assistant", "reasoning": "aaaaaa" },
                        "finish_reason": "length",
                    }],
                }),
                json!({
                    "id": "gen-loop",
                    "choices": [],
                    "usage": { "prompt_tokens": 100, "completion_tokens": 1000 },
                }),
            ],
            &[],
            true,
        ))
    };
    let openrouter_exhausted = start_openrouter(
        vec![
            openrouter_empty_length(),
            openrouter_empty_length(),
            openrouter_empty_length(),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    openrouter_exhausted.config_set("retries", json!(2));
    let output = openrouter_exhausted.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(!openrouter_exhausted.session.join("result.md").exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("gave up after 2 retries"), "{stderr}");
    assert!(stderr.contains("length"), "{stderr}");
    assert_eq!(openrouter_exhausted.fake.requests().len(), 3);
    assert_eq!(openrouter_exhausted.journal()[0]["output_tokens"], 1000);

    let openrouter_empty_stop = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-empty-stop",
                "choices": [{
                    "index": 0,
                    "delta": { "role": "assistant", "reasoning": "hmm", "content": "" },
                    "finish_reason": "stop",
                }],
            }),
            json!({
                "id": "gen-empty-stop",
                "choices": [],
                "usage": { "prompt_tokens": 40, "completion_tokens": 15 },
            }),
        ],
        &[],
        true,
    ));
    let openrouter_recovered = start_openrouter(
        vec![
            openrouter_empty_stop,
            openrouter_text_reply("Recovered OpenRouter.", 50, Some(10), 8),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    openrouter_recovered.run_to_reply();
    assert_eq!(openrouter_recovered.result(), "Recovered OpenRouter.");
    let second_messages = openrouter_recovered.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert!(
        second_messages
            .iter()
            .all(|item| item["role"] != "assistant")
    );
}

#[test]
fn openrouter_ignores_bash_transcript_edits_and_resumes_interrupted_call() {
    let edit_turn = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-edit",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_edit",
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": "{\"command\":\"cp edited.json \\\"$SMENOS_SESSION/transcript.json\\\"\"}",
                            },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-edit",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let run = start_openrouter(
        vec![edit_turn, openrouter_text_reply("Done.", 20, Some(0), 5)],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let edited = json!({
        "items": [
            openrouter_user("Summary."),
        ]
    });
    std::fs::write(run.workdir.join("edited.json"), edited.to_string()).expect("write edited");
    run.run_to_reply();
    let transcript = run.transcript();
    assert_eq!(transcript.len(), 4);
    assert_eq!(transcript[0], openrouter_user(TASK));
    assert_eq!(transcript[1]["role"], "assistant");
    assert_eq!(transcript[1]["tool_calls"][0]["id"], "call_edit");
    assert_eq!(transcript[2]["role"], "tool");
    assert_eq!(transcript[2]["tool_call_id"], "call_edit");
    assert_eq!(
        transcript[3],
        json!({ "role": "assistant", "content": "Done." })
    );
    assert_eq!(run.events(), ["model", "tool", "model", "end"]);
    assert!(!run.session.join("state/accepted.json").exists());

    let wait_turn = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-wait",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_wait",
                            "type": "function",
                            "function": {
                                "name": "bash",
                                "arguments": json!({ "command": WAITING_COMMAND }).to_string(),
                            },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-wait",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let interrupted = start_openrouter(
        vec![wait_turn, openrouter_text_reply("Resumed.", 30, Some(0), 5)],
        json!({ "api_key": "sk-or-v1-fixture" }),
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
    assert_eq!(second[3]["role"], "tool");
    assert_eq!(second[3]["tool_call_id"], "call_wait");
    assert!(
        second[3]["content"]
            .as_str()
            .expect("lost note")
            .contains("the agent process stopped before this call finished")
    );
}

#[test]
fn openrouter_config_validation_and_provider_mismatch_are_rejected() {
    let with_auth_base = Run::start(vec![]);
    with_auth_base.config_set("auth_base", json!("https://auth.openai.com"));
    with_auth_base.config_set("provider", json!("openrouter"));
    let output = with_auth_base.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unknown field `auth_base`"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let zero_max = start_openrouter(vec![], json!({ "api_key": "sk-or-v1-fixture" }));
    zero_max.config_set("max_output_tokens", json!(0));
    let output = zero_max.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("max_output_tokens is 0"));

    let switched = Run::start(vec![stream(&[message("First.")])]);
    switched.run_to_reply();
    let path = switched.session.join("config.json");
    let mut cfg: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
    cfg["provider"] = json!("openrouter");
    std::fs::write(&path, cfg.to_string()).expect("write");
    let output = switched.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("this session ran with provider"));
}

#[test]
fn openrouter_adversarial_stream_tool_calls_reasoning_and_auth_regressions() {
    let missing_index_tool_call = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-noidx",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "id": "call_noidx",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "{\"command\":\"touch should_not_run\"}" },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-noidx",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let empty_tool_calls_finish = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-empty-tc",
                "choices": [{ "index": 0, "delta": { "role": "assistant" }, "finish_reason": "tool_calls" }],
            }),
            json!({
                "id": "gen-empty-tc",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let missing_id_tool_call = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-noid",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "{\"command\":\"touch should_not_run\"}" },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-noid",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let missing_name_tool_call = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-noname",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_noname",
                            "type": "function",
                            "function": { "name": "", "arguments": "{\"command\":\"touch should_not_run\"}" },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-noname",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let run = start_openrouter(
        vec![
            missing_index_tool_call,
            empty_tool_calls_finish,
            missing_id_tool_call,
            missing_name_tool_call,
            openrouter_text_reply("Recovered after malformed calls.", 20, Some(0), 5),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    run.run_to_reply();
    assert_eq!(run.result(), "Recovered after malformed calls.");
    assert!(!run.workdir.join("should_not_run").exists());
    assert_eq!(
        run.events(),
        [
            "retry", "model", "retry", "model", "retry", "model", "retry", "model", "end"
        ]
    );

    let trailing_empty_finish_reason = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-len",
                "choices": [{
                    "index": 0,
                    "delta": { "role": "assistant", "content": "Cut off." },
                    "finish_reason": "length",
                }],
            }),
            json!({
                "id": "gen-len",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "" }],
                "usage": { "prompt_tokens": 20, "completion_tokens": 30 },
            }),
        ],
        &[],
        true,
    ));
    let run_len = start_openrouter(
        vec![
            trailing_empty_finish_reason,
            openrouter_text_reply("Continued.", 30, Some(0), 5),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    run_len.run_to_reply();
    assert_eq!(run_len.result(), "Continued.");
    assert_eq!(run_len.fake.requests().len(), 2);
    assert_eq!(
        run_len.journal()[0]["incomplete"],
        json!({ "reason": "length" })
    );

    let unflushed_eof_402 = Answer::RawStream(
        "data: {\"error\":{\"code\":402,\"message\":\"Out of credits at EOF\"}}\n".to_owned(),
    );
    let run_eof_402 = start_openrouter(
        vec![unflushed_eof_402],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = run_eof_402.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert_eq!(run_eof_402.fake.requests().len(), 1);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Out of credits at EOF"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let reasoning_edge = Answer::RawStream(openrouter_sse(
        &[
            json!({
                "id": "gen-r",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "reasoning_details": [
                            {
                                "type": "reasoning.text",
                                "text": "Part A. ",
                                "format": "anthropic-claude-v1",
                                "index": 0,
                            },
                        ],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-r",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "reasoning_details": [
                            {
                                "type": "reasoning.text",
                                "text": "Part B.",
                                "signature": "sig-merged",
                            },
                            {
                                "type": "reasoning.summary",
                                "summary": "Sum 1. ",
                                "index": 1,
                            },
                        ],
                    },
                    "finish_reason": null,
                }],
            }),
            json!({
                "id": "gen-r",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "reasoning_details": [
                            {
                                "type": "reasoning.summary",
                                "summary": "Sum 2.",
                            },
                            {
                                "type": "reasoning.encrypted",
                                "data": "blob-one",
                                "id": null,
                                "index": 0,
                            },
                            {
                                "type": "reasoning.encrypted",
                                "data": "blob-two",
                                "id": null,
                                "index": 0,
                            },
                        ],
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_r",
                            "type": "function",
                            "function": { "name": "bash", "arguments": "{\"command\":\"echo ok\"}" },
                        }],
                    },
                    "finish_reason": "tool_calls",
                }],
            }),
            json!({
                "id": "gen-r",
                "choices": [],
                "usage": { "prompt_tokens": 20, "completion_tokens": 10 },
            }),
        ],
        &[],
        true,
    ));
    let run_reasoning = start_openrouter(
        vec![
            reasoning_edge,
            openrouter_text_reply("Done.", 30, Some(0), 5),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    run_reasoning.run_to_reply();
    let second_messages = run_reasoning.fake.requests()[1].json()["messages"]
        .as_array()
        .expect("messages")
        .clone();
    assert_eq!(
        second_messages[2]["reasoning_details"],
        json!([
            {
                "type": "reasoning.text",
                "text": "Part A. Part B.",
                "signature": "sig-merged",
                "format": "anthropic-claude-v1",
                "index": 0,
            },
            {
                "type": "reasoning.summary",
                "summary": "Sum 1. Sum 2.",
                "index": 1,
            },
            {
                "type": "reasoning.encrypted",
                "data": "blob-one",
                "id": null,
                "index": 0,
            },
            {
                "type": "reasoning.encrypted",
                "data": "blob-two",
                "id": null,
                "index": 0,
            },
        ])
    );

    for bad_token in ["   ", "sk-or-v1 with space", "sk-or-v1-nonascii-\u{00e9}"] {
        let bad_run = start_openrouter(vec![], json!({ "api_key": bad_token }));
        let output = bad_run.run();
        assert_eq!(output.status.code(), Some(1));
        assert!(bad_run.fake.requests().is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("has no valid non-empty string api_key"),
            "{stderr}"
        );
        assert!(!stderr.contains(bad_token), "{stderr}");
    }
}
