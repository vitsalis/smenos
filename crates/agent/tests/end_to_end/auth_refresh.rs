use super::*;

#[test]
fn an_expiring_login_is_refreshed_and_rotated() {
    let run = Run::start_expiring(
        vec![
            Answer::Status(
                200,
                json!({ "access_token": "access-next", "refresh_token": "refresh-next", "expires_in": 7200 }),
            ),
            stream(&[message("Done.")]),
        ],
        200,
    );
    let before = unix_seconds();
    let output = run.run();
    assert!(output.status.success());
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/api/accounts/oauth/token");
    assert_eq!(
        requests[0].header("content-type"),
        "application/x-www-form-urlencoded"
    );
    let mut form: Vec<&str> = requests[0].body.split('&').collect();
    form.sort();
    assert_eq!(
        form,
        [
            "client_id=client-1",
            "grant_type=refresh_token",
            "refresh_token=refresh-current",
            "resource=https%3A%2F%2Fapi.openai.com%2Fv1",
        ]
    );
    assert_eq!(requests[1].header("authorization"), "Bearer access-next");
    let login_path = run.root.join("auth.json");
    let login: Value =
        serde_json::from_slice(&std::fs::read(&login_path).expect("read the login")).expect("JSON");
    assert_eq!(login["access_token"], "access-next");
    assert_eq!(login["refresh_token"], "refresh-next");
    assert_eq!(login["client_id"], "client-1");
    let expires_at = login["expires_at"].as_u64().expect("an expiry");
    assert!((before + 7200..=unix_seconds() + 7200).contains(&expires_at));
    let mode = std::fs::metadata(&login_path)
        .expect("login metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let mut printed = output.stdout;
    printed.extend(output.stderr);
    printed.extend(std::fs::read(run.session.join("journal.jsonl")).expect("journal"));
    let printed = String::from_utf8(printed).expect("UTF-8 output");
    for token in [
        "access-current",
        "refresh-current",
        "access-next",
        "refresh-next",
    ] {
        assert!(!printed.contains(token), "{token} was printed or journaled");
    }
}

#[test]
fn a_refused_refresh_ends_the_run_and_keeps_the_login() {
    let run = Run::start_expiring(
        vec![Answer::Status(401, json!({ "error": "invalid_grant" }))],
        200,
    );
    let login_before = std::fs::read(run.root.join("auth.json")).expect("read the login");
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("refused with status 401; log in again")
    );
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(
        std::fs::read(run.root.join("auth.json")).expect("read the login"),
        login_before
    );
    assert_eq!(run.events(), ["end"]);
}

#[test]
fn a_refresh_that_fails_in_passing_is_retried() {
    let run = Run::start_expiring(
        vec![
            Answer::Status(503, json!({ "error": "unavailable" })),
            Answer::Hangup,
            Answer::Status(
                200,
                json!({ "access_token": "access-next", "refresh_token": "refresh-next", "expires_in": 7200 }),
            ),
            stream(&[message("Done.")]),
        ],
        0,
    );
    run.run_to_reply();
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3].header("authorization"), "Bearer access-next");
    assert_eq!(run.events(), ["retry", "retry", "model", "end"]);
}

#[test]
fn a_refresh_that_stalls_is_cut_and_retried() {
    let run = Run::start_with(
        vec![
            Answer::Silence,
            Answer::Status(
                200,
                json!({ "access_token": "access-next", "refresh_token": "refresh-next", "expires_in": 7200 }),
            ),
            stream(&[message("Done.")]),
        ],
        0,
        1,
    );
    run.run_to_reply();
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[2].header("authorization"), "Bearer access-next");
    assert_eq!(run.events(), ["retry", "model", "end"]);
}

#[test]
fn an_agent_killed_during_a_command_resumes() {
    let waiting = call("c1", WAITING_COMMAND);
    let run = Run::start(vec![
        stream(std::slice::from_ref(&waiting)),
        stream(&[message("Done.")]),
    ]);
    let mut agent = run.agent().spawn().expect("start the agent");
    let process = run.wait_for_started();
    agent.kill().expect("kill the agent");
    agent.wait().expect("wait for the agent");
    run.release(&process);
    assert_eq!(run.transcript(), vec![user(TASK), sent(waiting.clone())]);
    run.run_to_reply();
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 2);
    let input = &inputs[1];
    assert_eq!(input.len(), 3);
    assert_eq!(input[1], sent(waiting));
    assert_eq!(input[2]["call_id"], "c1");
    assert!(
        output(&input[2])
            .starts_with("[agent] the agent process stopped before this call finished")
    );
    assert_eq!(run.result(), "Done.");
    let requests = run.fake.requests();
    assert_eq!(
        requests[0].json()["prompt_cache_key"],
        requests[1].json()["prompt_cache_key"]
    );
    let transcript = run.transcript();
    assert_eq!(transcript.len(), 4);
    assert_eq!(transcript[3], sent(message("Done.")));
    let state: Value = serde_json::from_slice(
        &std::fs::read(run.session.join("state/state.json")).expect("read state"),
    )
    .expect("state json");
    assert_eq!(state["turns"], 2);
    assert_eq!(state["input_tokens"], 200);
    assert_eq!(state["cached_input_tokens"], 80);
    assert_eq!(state["output_tokens"], 20);
}

#[test]
fn the_usage_limit_ends_the_run_with_its_own_status() {
    let run = Run::start(vec![Answer::Status(
        429,
        json!({ "error": { "code": USAGE_LIMIT_CODE } }),
    )]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert_eq!(run.fake.requests().len(), 1);
    let journal = run.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "usage_limit");
    assert_eq!(
        journal[0]["message"],
        r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded"}}"#
    );
    assert!(!run.session.join("result.md").exists());
}

fn usage_limit_reported(answer: Answer) {
    let run = Run::start(vec![answer]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "agent: the subscription's usage limit is reached: {}\n",
            json!(USAGE_LIMIT_MESSAGE)
        )
    );
    assert_eq!(run.fake.requests().len(), 1);
    let journal = run.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "usage_limit");
    assert_eq!(journal[0]["message"], USAGE_LIMIT_MESSAGE);
}

#[test]
fn a_usage_limit_in_an_error_body_ends_the_agent_with_the_apis_message() {
    usage_limit_reported(Answer::Status(
        429,
        json!({ "error": { "code": USAGE_LIMIT_CODE, "message": USAGE_LIMIT_MESSAGE } }),
    ));
}

#[test]
fn a_usage_limit_inside_the_stream_ends_the_agent_with_the_apis_message() {
    usage_limit_reported(Answer::Stream(vec![json!({
        "type": "error",
        "error": { "code": USAGE_LIMIT_CODE, "message": USAGE_LIMIT_MESSAGE },
    })]));
    usage_limit_reported(Answer::Stream(vec![json!({
        "type": "response.failed",
        "response": { "error": { "code": USAGE_LIMIT_CODE, "message": USAGE_LIMIT_MESSAGE } },
    })]));
}

#[test]
fn a_usage_limit_event_without_a_message_is_reported_as_received() {
    let event = json!({ "type": "error", "code": USAGE_LIMIT_CODE });
    let run = Run::start(vec![Answer::Stream(vec![event.clone()])]);
    let output = run.run();
    assert_eq!(output.status.code(), Some(USAGE_LIMIT_STATUS));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        format!(
            "agent: the subscription's usage limit is reached: {}\n",
            json!(event.to_string())
        )
    );
    assert_eq!(run.journal()[0]["message"], event.to_string());
}

#[test]
fn a_second_process_on_the_session_is_refused() {
    let run = Run::start(vec![
        stream(&[call("c1", WAITING_COMMAND)]),
        stream(&[message("Done.")]),
    ]);
    let first = run.agent().spawn().expect("start the first agent");
    let process = run.wait_for_started();
    let second = run.run();
    assert_eq!(second.status.code(), Some(LOCKED_STATUS));
    assert_eq!(
        String::from_utf8_lossy(&second.stderr),
        "agent: another process runs this session\n"
    );
    assert_eq!(run.fake.requests().len(), 1);
    assert_eq!(run.events(), ["model"]);
    run.release(&process);
    let first = first.wait_with_output().expect("wait for the first agent");
    assert!(first.status.success());
    assert_eq!(run.result(), "Done.");
}

#[test]
fn openai_static_api_key_runs_without_refresh_and_rejects_expired_or_mixed_logins() {
    let valid_run = Run::start(vec![stream(&[message("OpenAI static key ok.")])]);
    std::fs::write(
        valid_run.root.join("auth.json"),
        json!({ "provider": "openai-responses", "api_key": "sk-proj-static-test-key" }).to_string(),
    )
    .expect("write static openai api_key");
    valid_run.run_to_reply();
    assert_eq!(valid_run.result(), "OpenAI static key ok.");
    let requests = valid_run.fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/responses");
    assert_eq!(
        requests[0].header("authorization"),
        "Bearer sk-proj-static-test-key"
    );

    let lib_run = Run::start(vec![stream(&[message("Library run_session ok.")])]);
    std::fs::write(
        lib_run.root.join("auth.json"),
        json!({ "api_key": "sk-proj-lib-key", "expires_at": unix_seconds() + 3600 }).to_string(),
    )
    .expect("write static openai api_key with future expiry");
    assert_eq!(
        agent::run_session_cli(&lib_run.session),
        std::process::ExitCode::SUCCESS
    );
    assert_eq!(lib_run.result(), "Library run_session ok.");

    let expired_run = Run::start(vec![]);
    std::fs::write(
        expired_run.root.join("auth.json"),
        json!({ "api_key": "sk-proj-expired", "expires_at": 1 }).to_string(),
    )
    .expect("write expired static openai api_key");
    let expired_out = expired_run.run();
    assert_eq!(expired_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&expired_out.stderr).contains("has expired"),
        "{}",
        String::from_utf8_lossy(&expired_out.stderr)
    );
    assert!(expired_run.fake.requests().is_empty());

    for mixed in [
        json!({ "api_key": "sk-proj-1", "access_token": "tok" }),
        json!({ "api_key": "sk-proj-1", "refresh_token": "ref" }),
        json!({ "api_key": "sk-proj-1", "client_id": "cid" }),
    ] {
        let mixed_run = Run::start(vec![]);
        std::fs::write(mixed_run.root.join("auth.json"), mixed.to_string())
            .expect("write mixed auth");
        let mixed_out = mixed_run.run();
        assert_eq!(mixed_out.status.code(), Some(1));
        assert!(
            String::from_utf8_lossy(&mixed_out.stderr).contains("mixes api_key with OAuth"),
            "{}",
            String::from_utf8_lossy(&mixed_out.stderr)
        );
        assert!(mixed_run.fake.requests().is_empty());
    }
}
