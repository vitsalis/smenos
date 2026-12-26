use super::*;

#[test]
fn smenos_auth_login_list_and_remove_cover_api_key_chatgpt_oauth_and_legacy_accounts() {
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};

    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("the tests' directory")
        .join(format!(
            "auth-cli-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
    let config_dir = root.join("smenos-cfg");

    let run_auth = |args: &[&str], stdin_data: Option<&str>| -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &config_dir)
            .args(args)
            .stdin(if stdin_data.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn smenos auth");
        if let Some(input) = stdin_data {
            let mut pipe = child.stdin.take().expect("stdin pipe");
            let _ = pipe.write_all(input.as_bytes());
        }
        child.wait_with_output().expect("wait smenos auth")
    };

    let empty_list = run_auth(&["auth", "list"], None);
    assert!(empty_list.status.success());
    assert_eq!(String::from_utf8_lossy(&empty_list.stdout), "");

    let login_openai = run_auth(
        &["auth", "login", "openai"],
        Some("  sk-openai-sec-111  \r\n"),
    );
    assert!(
        login_openai.status.success(),
        "{}",
        String::from_utf8_lossy(&login_openai.stderr)
    );
    let openai_auth_path = config_dir.join("accounts/openai/auth.json");
    assert_eq!(
        std::fs::metadata(&config_dir)
            .expect("config dir meta")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(config_dir.join("accounts"))
            .expect("accounts dir meta")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(config_dir.join("accounts/openai"))
            .expect("account dir meta")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&openai_auth_path)
            .expect("auth.json meta")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let openai_json: Value = serde_json::from_str(&read(&openai_auth_path)).expect("openai auth");
    assert_eq!(
        openai_json,
        json!({
            "provider": "openai-responses",
            "api_key": "sk-openai-sec-111",
        })
    );

    let login_claude = run_auth(
        &["auth", "login", "anthropic", "--account", "claude-work"],
        Some("sk-ant-sec-222\n"),
    );
    assert!(
        login_claude.status.success(),
        "{}",
        String::from_utf8_lossy(&login_claude.stderr)
    );
    let claude_json: Value =
        serde_json::from_str(&read(&config_dir.join("accounts/claude-work/auth.json")))
            .expect("claude auth");
    assert_eq!(
        claude_json,
        json!({
            "provider": "anthropic",
            "api_key": "sk-ant-sec-222",
        })
    );

    let login_or = run_auth(&["auth", "login", "openrouter"], Some("sk-or-sec-333\n"));
    assert!(login_or.status.success());

    let bad_provider = run_auth(&["auth", "login", "gemini"], Some("k\n"));
    assert_eq!(bad_provider.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_provider.stderr).contains("unknown provider"));

    let bad_account = run_auth(
        &["auth", "login", "openai", "--account", "Bad_Upper"],
        Some("k\n"),
    );
    assert_eq!(bad_account.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_account.stderr).contains("account name"));

    let bad_flag_combo = run_auth(
        &["auth", "login", "openai", "--client-id", "cid"],
        Some("k\n"),
    );
    assert_eq!(bad_flag_combo.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad_flag_combo.stderr)
            .contains("--client-id and --auth-base require --chatgpt"),
        "{}",
        String::from_utf8_lossy(&bad_flag_combo.stderr)
    );

    let bad_chatgpt_provider = run_auth(
        &[
            "auth",
            "login",
            "anthropic",
            "--chatgpt",
            "--client-id",
            "cid",
        ],
        None,
    );
    assert_eq!(bad_chatgpt_provider.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_chatgpt_provider.stderr).contains("--chatgpt"));

    let bad_key = run_auth(&["auth", "login", "openai"], Some("bad key with spaces\n"));
    assert_eq!(bad_key.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&bad_key.stderr).contains("printable ASCII"));

    let oauth_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock oauth");
    let oauth_port = oauth_listener.local_addr().expect("oauth addr").port();
    let (token_tx, token_rx) = mpsc::channel::<BTreeMap<String, String>>();
    std::thread::spawn(move || {
        let (stream, _) = oauth_listener.accept().expect("accept token post");
        let mut reader = BufReader::new(stream.try_clone().expect("clone oauth stream"));
        let mut request_line = String::new();
        reader.read_line(&mut request_line).expect("read req line");
        assert_eq!(
            request_line.trim(),
            "POST /api/accounts/oauth/token HTTP/1.1"
        );
        let mut content_length = 0_usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read header");
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, val)) = trimmed.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = val.trim().parse().expect("content-length");
            }
        }
        let mut body = vec![0_u8; content_length];
        reader.read_exact(&mut body).expect("read token form");
        let body_str = String::from_utf8(body).expect("utf8 form");
        let mut form = BTreeMap::new();
        for pair in body_str.split('&') {
            let (k, v) = pair.split_once('=').expect("form pair");
            form.insert(test_url_decode(k), test_url_decode(v));
        }
        token_tx.send(form).expect("send form");
        let reply_body = json!({
            "access_token": "at-pkce-sec-444",
            "refresh_token": "rt-pkce-sec-555",
            "expires_in": 3600,
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            reply_body.len(),
            reply_body
        );
        let mut writer = stream;
        writer.write_all(response.as_bytes()).expect("write token");
        writer.flush().expect("flush token");
    });

    let mut oauth_child = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .args([
            "auth",
            "login",
            "openai",
            "--account",
            "chatgpt-pkce",
            "--chatgpt",
            "--client-id",
            "client-pkce-1",
            "--auth-base",
            &format!("http://127.0.0.1:{oauth_port}"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn chatgpt login");

    let stderr_pipe = oauth_child.stderr.take().expect("stderr pipe");
    let mut stderr_reader = BufReader::new(stderr_pipe);
    let authorize_url = loop {
        let mut line = String::new();
        let read_bytes = stderr_reader.read_line(&mut line).expect("read stderr");
        assert!(read_bytes > 0, "oauth login exited before printing URL");
        let trimmed = line.trim();
        if trimmed.starts_with("http://127.0.0.1:") {
            break trimmed.to_owned();
        }
    };
    let (_, query_str) = authorize_url.split_once('?').expect("authorize query");
    let mut auth_params = BTreeMap::new();
    for pair in query_str.split('&') {
        let (k, v) = pair.split_once('=').expect("query kv");
        auth_params.insert(test_url_decode(k), test_url_decode(v));
    }
    assert_eq!(
        auth_params.get("response_type").map(String::as_str),
        Some("code")
    );
    assert_eq!(
        auth_params.get("client_id").map(String::as_str),
        Some("client-pkce-1")
    );
    assert_eq!(
        auth_params.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    let redirect_uri = auth_params.get("redirect_uri").expect("redirect_uri");
    let state = auth_params.get("state").expect("state");
    let challenge = auth_params.get("code_challenge").expect("code_challenge");
    let cb_addr = redirect_uri
        .strip_prefix("http://")
        .expect("http redirect")
        .split('/')
        .next()
        .expect("callback host:port");

    let mut cb_stream = TcpStream::connect(cb_addr).expect("connect callback");
    write!(
        cb_stream,
        "GET /auth/callback?code=code-xyz-987&state={state} HTTP/1.1\r\nHost: {cb_addr}\r\nConnection: close\r\n\r\n"
    )
    .expect("write callback get");
    let mut cb_response = String::new();
    cb_stream
        .read_to_string(&mut cb_response)
        .expect("read callback response");
    assert!(
        cb_response.starts_with("HTTP/1.1 200 OK\r\n"),
        "{cb_response}"
    );
    assert!(
        cb_response.ends_with("Sign-in complete; you may close this tab."),
        "{cb_response}"
    );

    let oauth_status = exited(&mut oauth_child);
    assert!(oauth_status.success());

    let token_form = token_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("token form received");
    assert_eq!(
        token_form.get("grant_type").map(String::as_str),
        Some("authorization_code")
    );
    assert_eq!(
        token_form.get("client_id").map(String::as_str),
        Some("client-pkce-1")
    );
    assert_eq!(
        token_form.get("code").map(String::as_str),
        Some("code-xyz-987")
    );
    assert_eq!(token_form.get("redirect_uri"), Some(redirect_uri));
    assert_eq!(
        token_form.get("resource").map(String::as_str),
        Some("https://api.openai.com/v1")
    );
    let verifier = token_form.get("code_verifier").expect("code_verifier");
    let computed_challenge = test_base64url_nopad(&agent::sha256(verifier.as_bytes()));
    assert_eq!(&computed_challenge, challenge);

    let pkce_path = config_dir.join("accounts/chatgpt-pkce/auth.json");
    assert_eq!(
        std::fs::metadata(&pkce_path)
            .expect("pkce meta")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let pkce_json: Value = serde_json::from_str(&read(&pkce_path)).expect("pkce json");
    assert_eq!(pkce_json["provider"], "openai-responses");
    assert_eq!(pkce_json["access_token"], "at-pkce-sec-444");
    assert_eq!(pkce_json["refresh_token"], "rt-pkce-sec-555");
    assert_eq!(pkce_json["client_id"], "client-pkce-1");
    assert_eq!(
        pkce_json["auth_base"],
        format!("http://127.0.0.1:{oauth_port}")
    );
    assert!(pkce_json["expires_at"].as_i64().unwrap_or(0) > 1_700_000_000);

    std::fs::create_dir_all(config_dir.join("accounts/expired-key")).expect("mkdir expired-key");
    std::fs::write(
        config_dir.join("accounts/expired-key/auth.json"),
        json!({
            "provider": "anthropic",
            "api_key": "sk-expired-sec-666",
            "expires_at": 1,
        })
        .to_string(),
    )
    .expect("write expired-key");

    std::fs::create_dir_all(config_dir.join("accounts/refresh-oauth"))
        .expect("mkdir refresh-oauth");
    std::fs::write(
        config_dir.join("accounts/refresh-oauth/auth.json"),
        json!({
            "provider": "openai-responses",
            "access_token": "at-exp-sec-777",
            "refresh_token": "rt-exp-sec-888",
            "client_id": "cid",
            "expires_at": 1,
        })
        .to_string(),
    )
    .expect("write refresh-oauth");

    std::fs::create_dir_all(config_dir.join("accounts/mixed-broken")).expect("mkdir mixed-broken");
    std::fs::write(
        config_dir.join("accounts/mixed-broken/auth.json"),
        json!({
            "provider": "openai-responses",
            "api_key": "sk-mix-sec-999",
            "access_token": "at-mix-sec-000",
        })
        .to_string(),
    )
    .expect("write mixed-broken");

    std::fs::create_dir_all(config_dir.join("accounts/claude-missing-provider"))
        .expect("mkdir claude-missing-provider");
    std::fs::write(
        config_dir.join("accounts/claude-missing-provider/auth.json"),
        json!({
            "api_key": "sk-claude-legacy-sec-def",
        })
        .to_string(),
    )
    .expect("write claude-missing-provider");

    std::fs::create_dir_all(config_dir.join("accounts/anthropic-bad-oauth"))
        .expect("mkdir anthropic-bad-oauth");
    std::fs::write(
        config_dir.join("accounts/anthropic-bad-oauth/auth.json"),
        json!({
            "provider": "anthropic",
            "access_token": "at-ant-old-sec-ghi",
        })
        .to_string(),
    )
    .expect("write anthropic-bad-oauth");

    std::fs::create_dir_all(config_dir.join("accounts/openai-missing-provider-oauth"))
        .expect("mkdir openai-missing-provider-oauth");
    std::fs::write(
        config_dir.join("accounts/openai-missing-provider-oauth/auth.json"),
        json!({
            "access_token": "at-oai-missing-prov-jkl",
            "refresh_token": "rt-oai-missing-prov-mno",
            "client_id": "cid",
            "expires_at": 9_999_999_999_u64,
        })
        .to_string(),
    )
    .expect("write openai-missing-provider-oauth");

    let listed = run_auth(&["auth", "list"], None);
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let list_out = String::from_utf8_lossy(&listed.stdout);
    for secret in [
        "sk-openai-sec-111",
        "sk-ant-sec-222",
        "sk-or-sec-333",
        "at-pkce-sec-444",
        "rt-pkce-sec-555",
        "sk-expired-sec-666",
        "at-exp-sec-777",
        "rt-exp-sec-888",
        "sk-mix-sec-999",
        "at-mix-sec-000",
        "sk-claude-legacy-sec-def",
        "at-ant-old-sec-ghi",
        "at-oai-missing-prov-jkl",
        "rt-oai-missing-prov-mno",
    ] {
        assert!(
            !list_out.contains(secret),
            "secret leaked in auth list: {list_out}"
        );
    }
    assert_eq!(
        list_out,
        concat!(
            "anthropic-bad-oauth\tanthropic\toauth\tinvalid\n",
            "chatgpt-pkce\topenai-responses\toauth\tvalid\n",
            "claude-missing-provider\tunknown\tapi_key\tinvalid\n",
            "claude-work\tanthropic\tapi_key\tvalid\n",
            "expired-key\tanthropic\tapi_key\texpired\n",
            "mixed-broken\topenai-responses\tapi_key\tinvalid\n",
            "openai\topenai-responses\tapi_key\tvalid\n",
            "openai-missing-provider-oauth\tunknown\toauth\tinvalid\n",
            "openrouter\topenrouter\tapi_key\tvalid\n",
            "refresh-oauth\topenai-responses\toauth\trefreshable\n",
        )
    );

    let removed = run_auth(&["auth", "remove", "claude-work"], None);
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert!(!config_dir.join("accounts/claude-work").exists());

    let remove_missing = run_auth(&["auth", "remove", "claude-work"], None);
    assert_eq!(remove_missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&remove_missing.stderr).contains("does not exist"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn builtin_agent_subcommand_scaffolding_progressive_defaults_relative_paths_and_openai_api_key() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("the tests' directory")
        .join(format!(
            "scaffold-defaults-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
    let config_dir = root.join("smenos-cfg");
    std::fs::create_dir_all(&root).expect("create root");

    let usage_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["agent"])
        .output()
        .expect("run smenos agent");
    assert_eq!(usage_out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&usage_out.stderr),
        "usage: smenos agent run <session>\n"
    );

    let missing_session_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["agent", "run", "./no-such-session"])
        .output()
        .expect("run smenos agent run");
    assert_eq!(missing_session_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing_session_out.stderr).starts_with("agent: "),
        "{}",
        String::from_utf8_lossy(&missing_session_out.stderr)
    );

    for (sub, objective_flag, expected_kind) in [
        ("pkg-single", None, "single-direction"),
        ("pkg-pareto", Some("pareto-frontier"), "pareto-frontier"),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_smenos"));
        cmd.env("SMENOS_CONFIG_DIR", &config_dir)
            .current_dir(&root)
            .args(["init-package", &format!("./{sub}")]);
        if let Some(obj) = objective_flag {
            cmd.args(["--objective", obj]);
        }
        let out = cmd.output().expect("init-package");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let manifest_val: Value =
            serde_json::from_str(&read(&root.join(sub).join("manifest.json")))
                .expect("manifest.json");
        assert_eq!(manifest_val["judge"]["sandbox"], "bwrap");
        assert_eq!(manifest_val["judge"]["time_limit_seconds"], 30);
        assert_eq!(manifest_val["judge"]["memory_bytes"], 536_870_912_u64);
        assert_eq!(manifest_val["objective"]["kind"], expected_kind);
        assert!(root.join(sub).join("brief.md").is_file());
        assert!(root.join(sub).join("public").is_dir());
        assert!(root.join(sub).join("workspace").is_dir());
        assert!(root.join(sub).join("judge/judge.py").is_file());
    }

    let dup_pkg = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["init-package", "./pkg-single"])
        .output()
        .expect("dup init-package");
    assert_eq!(dup_pkg.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&dup_pkg.stderr).contains("already exists"));

    let init_default = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["init", "./run-default", "--package", "./pkg-single"])
        .output()
        .expect("init openai-responses default");
    assert!(
        init_default.status.success(),
        "{}",
        String::from_utf8_lossy(&init_default.stderr)
    );
    let default_cfg: Value =
        serde_json::from_str(&read(&root.join("run-default/config.json"))).expect("default config");
    assert_eq!(default_cfg.as_object().expect("obj").len(), 7);
    assert_eq!(default_cfg["package"], "../pkg-single");
    assert_eq!(default_cfg["provider"], "openai-responses");
    assert_eq!(default_cfg["model"], "gpt-5");
    assert_eq!(default_cfg["agents"], 4);
    assert_eq!(default_cfg["minutes"], 30.0);
    assert_eq!(default_cfg["budget_dollars"], 25.0);
    assert_eq!(
        default_cfg["prices"],
        json!({"input": 1.25, "cached_input": 0.125, "output": 10.0})
    );

    let init_ant = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args([
            "init",
            "./run-ant",
            "--package",
            "./pkg-single",
            "--provider",
            "anthropic",
        ])
        .output()
        .expect("init anthropic");
    assert!(
        init_ant.status.success(),
        "{}",
        String::from_utf8_lossy(&init_ant.stderr)
    );
    let ant_cfg: Value =
        serde_json::from_str(&read(&root.join("run-ant/config.json"))).expect("ant config");
    assert_eq!(ant_cfg["provider"], "anthropic");
    assert_eq!(ant_cfg["model"], "claude-opus-4-6");
    assert_eq!(
        ant_cfg["prices"],
        json!({"input": 5.0, "cached_input": 0.5, "output": 25.0})
    );

    let dup_init = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["init", "./run-ant", "--package", "./pkg-single"])
        .output()
        .expect("dup init");
    assert_eq!(dup_init.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&dup_init.stderr).contains("already exists"));

    let init_or = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args([
            "init",
            "./run-or",
            "--package",
            "./pkg-pareto",
            "--provider",
            "openrouter",
            "--account",
            "or-team",
        ])
        .output()
        .expect("init openrouter");
    assert!(init_or.status.success());
    let or_cfg: Value =
        serde_json::from_str(&read(&root.join("run-or/config.json"))).expect("or config");
    assert_eq!(or_cfg.as_object().expect("obj").len(), 8);
    assert_eq!(or_cfg["provider"], "openrouter");
    assert_eq!(or_cfg["model"], "openai/gpt-5");
    assert_eq!(or_cfg["account"], "or-team");

    let mut login_child = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .args(["auth", "login", "openai"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn auth login openai");
    login_child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"sk-static-openai-e2e\n")
        .expect("write key");
    assert!(
        login_child
            .wait_with_output()
            .expect("wait login")
            .status
            .success()
    );

    let init_oai = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args([
            "init",
            "./runs/live-oai",
            "--package",
            "./pkg-single",
            "--provider",
            "openai-responses",
            "--agents",
            "1",
            "--minutes",
            "1",
            "--budget-dollars",
            "5",
        ])
        .output()
        .expect("init openai");
    assert!(
        init_oai.status.success(),
        "{}",
        String::from_utf8_lossy(&init_oai.stderr)
    );

    let sse_turn_1 = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "call_id": "call_sub_1",
                "name": "bash",
                "arguments": json!({
                    "command": "printf '{\"value\": 42.5}\\n' > solution.json && s=$(submit solution.json) && until results | grep -q \"^$s\t\"; do sleep 0.02; done && results"
                }).to_string(),
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 100,
                    "input_tokens_details": { "cached_tokens": 0 },
                    "output_tokens": 25,
                }
            }
        })
    );
    let sse_turn_2 = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Submitted value 42.5." }],
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 140,
                    "input_tokens_details": { "cached_tokens": 50 },
                    "output_tokens": 12,
                }
            }
        })
    );

    let model_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock openai");
    let model_port = model_listener.local_addr().expect("addr").port();
    let seen_auth = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let seen_auth_bg = Arc::clone(&seen_auth);
    std::thread::spawn(move || {
        for (stream, sse_body) in model_listener
            .incoming()
            .flatten()
            .zip(vec![sse_turn_1, sse_turn_2])
        {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0_usize;
            let mut auth_header = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, val)) = trimmed.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = val.trim().parse().unwrap_or(0);
                    } else if name.eq_ignore_ascii_case("authorization") {
                        auth_header = Some(val.trim().to_owned());
                    }
                }
            }
            if content_length > 0 {
                let mut body = vec![0_u8; content_length];
                let _ = reader.read_exact(&mut body);
            }
            seen_auth_bg
                .lock()
                .expect("lock")
                .push((req_line.trim().to_owned(), auth_header));
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            let mut writer = stream;
            let _ = writer.write_all(resp.as_bytes());
            let _ = writer.flush();
        }
    });

    let run_dir = root.join("runs/live-oai");
    let mut minimal_cfg: Value =
        serde_json::from_str(&read(&run_dir.join("config.json"))).expect("read oai cfg");
    minimal_cfg
        .as_object_mut()
        .expect("cfg obj")
        .remove("provider");
    minimal_cfg["package"] = json!("../../pkg-single");
    minimal_cfg["api_base"] = json!(format!("http://127.0.0.1:{model_port}/v1"));
    minimal_cfg["minutes"] = json!(1.0);
    std::fs::write(run_dir.join("config.json"), minimal_cfg.to_string()).expect("write minimal");

    let run_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &config_dir)
        .current_dir(&root)
        .args(["run", "./runs/live-oai"])
        .output()
        .expect("run minimal smenos");
    assert!(
        run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_out.stdout),
        "smenos: the run ended: agents_finished\n"
    );

    let embedded_prompt = include_str!("../../../agent/prompt.md");
    assert_eq!(read(&run_dir.join("agents/1/prompt.md")), embedded_prompt);
    let agent_snap: Value =
        serde_json::from_str(&read(&run_dir.join("agents/1/config.json"))).expect("agent config");
    assert_eq!(agent_snap["reasoning_effort"], "high");
    assert_eq!(agent_snap["bash_timeout_seconds"], 120);
    assert_eq!(agent_snap["bash_timeout_seconds_max"], 300);
    assert_eq!(agent_snap["bash_output_bytes_max"], 40000);
    assert_eq!(agent_snap["context_window_tokens"], 272000);
    assert_eq!(agent_snap["model_call_seconds_max"], 900);
    assert_eq!(agent_snap["retries"], 3);
    assert_eq!(agent_snap["retry_wait_seconds"], 10);
    assert_eq!(agent_snap["refusals_max"], 3);

    let record_sol: Value =
        serde_json::from_str(&read(&run_dir.join("record/solution.json"))).expect("record");
    assert_eq!(record_sol["value"], 42.5);

    let seen = seen_auth.lock().expect("lock seen");
    assert_eq!(seen.len(), 2);
    for (req_line, auth) in seen.iter() {
        assert_eq!(req_line, "POST /v1/responses HTTP/1.1");
        assert_eq!(auth.as_deref(), Some("Bearer sk-static-openai-e2e"));
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn config_account_conflicts_missing_login_mixed_oauth_tilde_paths_and_role_switch_defaults() {
    let missing_acct = Swarm::new(&["exit 0"]).with("account", json!("missing-team"));
    let missing_err = missing_acct.refused();
    assert!(
        missing_err.contains("smenos auth login openai --account missing-team"),
        "{missing_err}"
    );

    let mixed_swarm = Swarm::new(&["exit 1"])
        .with("sandbox", json!("bwrap"))
        .with("api_base", json!("http://127.0.0.1:9/v1"));
    mixed_swarm.add_account(
        "openai",
        &json!({
            "provider": "openai-responses",
            "api_key": "sk-123",
            "access_token": "at-456",
        })
        .to_string(),
    );
    let mixed_err = mixed_swarm.refused();
    assert!(
        mixed_err.contains("mixes api_key with OAuth fields"),
        "{mixed_err}"
    );
    assert!(!mixed_swarm.run.join("journal.jsonl").exists());

    let role_missing_model = Swarm::new(&["exit 0"])
        .with(
            "agents",
            json!([
                {
                    "name": "claude-slot",
                    "count": 1,
                    "provider": "anthropic",
                }
            ]),
        )
        .refused();
    assert!(
        role_missing_model.contains("switches provider to \"anthropic\" without model"),
        "{role_missing_model}"
    );

    let mut tilde_and_role = Swarm::new(&[
        "echo 9 > answer; submit answer; await judged 1; echo done > ../result.md; exit 0",
    ])
    .with("minutes", json!(1.0));
    let fake_home = tilde_and_role.root.join("fake-home");
    std::fs::create_dir_all(fake_home.join("pkg")).expect("mkdir fake_home pkg");
    std::fs::write(fake_home.join("pkg/brief.md"), PROBLEM).expect("write brief");
    std::fs::write(
        fake_home.join("pkg/manifest.json"),
        json!({
            "roles": { "claude-slot": "seed" },
            "objective": { "kind": "single-direction", "direction": "lower" },
            "judge": {
                "sandbox": "none",
                "command": JUDGE,
                "time_limit_seconds": 30,
                "memory_bytes": 67108864,
            }
        })
        .to_string(),
    )
    .expect("write manifest");
    std::fs::write(fake_home.join("role-brief.md"), "Focus on bounds.\n").expect("write brief");
    let cfg_dir = tilde_and_role.root.join("smenos-config");
    std::fs::create_dir_all(cfg_dir.join("accounts/anthropic")).expect("mkdir accounts anthropic");
    std::fs::write(
        cfg_dir.join("accounts/anthropic/auth.json"),
        json!({"provider": "anthropic", "api_key": "sk-ant-primary"}).to_string(),
    )
    .expect("write primary anthropic auth");

    tilde_and_role.config["package"] = json!("~/pkg");
    tilde_and_role.config["agents"] = json!([
        {
            "name": "claude-slot",
            "count": 1,
            "provider": "anthropic",
            "model": "claude-opus-4-6",
            "brief": "~/role-brief.md",
        }
    ]);
    tilde_and_role.config_write();

    let tilde_out = tilde_and_role
        .command("run")
        .env("HOME", &fake_home)
        .output()
        .expect("run tilde swarm");
    assert!(
        tilde_out.status.success(),
        "{}",
        String::from_utf8_lossy(&tilde_out.stderr)
    );
    let agent_cfg: Value =
        serde_json::from_str(&read(&tilde_and_role.run.join("agents/1/config.json")))
            .expect("agent 1 config");
    assert_eq!(agent_cfg["provider"], "anthropic");
    assert_eq!(agent_cfg["api_base"], "https://api.anthropic.com/v1");
    assert_eq!(agent_cfg["max_output_tokens"], 32768);
    assert_eq!(agent_cfg["context_window_tokens"], 200000);
    assert_eq!(
        agent_cfg["auth_file"],
        cfg_dir
            .join("accounts/anthropic/auth.json")
            .display()
            .to_string()
    );
}

#[test]
fn smenos_stop_status_json_and_live_replace_account() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock proxy upstream");
    let port = listener.local_addr().expect("addr").port();
    let seen_tokens = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen_tokens);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0_usize;
            let mut auth_val = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, val)) = trimmed.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = val.trim().parse().unwrap_or(0);
                    } else if name.eq_ignore_ascii_case("authorization") {
                        auth_val = val.trim().to_owned();
                    }
                }
            }
            if content_length > 0 {
                let mut discard = vec![0_u8; content_length];
                let _ = reader.read_exact(&mut discard);
            }
            seen_bg.lock().expect("lock").push(auth_val.clone());
            let body = format!("{{\"seen\":{auth_val:?}}}");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let mut writer = stream;
            let _ = writer.write_all(resp.as_bytes());
            let _ = writer.flush();
        }
    });

    let probe_py = r#"python3 -c '
import json, socket
sock_path = json.load(open("../config.json"))["proxy_socket"]
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
req = b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
s.sendall(req)
chunks = []
while True:
    d = s.recv(4096)
    if not d:
        break
    chunks.append(d)
s.close()
raw = b"".join(chunks).decode("utf-8", "replace")
body = raw.split("\r\n\r\n", 1)[1]
open("proxy_reply.json", "w").write(body)
'"#;

    let agent1_script =
        format!("{probe_py}\ncp proxy_reply.json answer\nsubmit answer >/dev/null\nidle");
    let swarm = Swarm::new(&[&agent1_script])
        .with("sandbox", json!("bwrap"))
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
        .judge_json(json!({
            "sandbox": "none",
            "command": r#"v=$(cat answer)
case "$v" in
  *sk-acct-one*) echo '{"status":"valid","score":10,"feedback":"acct1"}' ;;
  *sk-acct-two*)
    touch "$PACKAGE/acct2-judging"
    until [ -e "$PACKAGE/open-acct2" ]; do sleep 0.02; done
    echo '{"status":"valid","score":5,"feedback":"acct2"}'
    ;;
  *) echo '{"status":"invalid","feedback":"unexpected"}' ;;
esac"#,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 60,
            "memory_bytes": 67108864,
        }));

    let cfg_dir = swarm.root.join("smenos-config");
    std::fs::create_dir_all(cfg_dir.join("accounts/acct-one")).expect("mkdir acct-one");
    std::fs::write(
        cfg_dir.join("accounts/acct-one/auth.json"),
        json!({"provider": "openai-responses", "api_key": "sk-acct-one"}).to_string(),
    )
    .expect("write acct-one");
    std::fs::create_dir_all(cfg_dir.join("accounts/acct-two")).expect("mkdir acct-two");
    std::fs::write(
        cfg_dir.join("accounts/acct-two/auth.json"),
        json!({"provider": "openai-responses", "api_key": "sk-acct-two"}).to_string(),
    )
    .expect("write acct-two");

    let mut swarm = swarm.with("account", json!("acct-one"));
    swarm
        .config
        .as_object_mut()
        .expect("cfg obj")
        .remove("auth_file");

    let child = swarm.spawn();
    wait_for("submission 1 judged with acct-one", || {
        swarm.run.join("results/1/1.json").exists()
    });
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("1", 1)["measure"], 10.0);

    let replace_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .current_dir(&swarm.root)
        .args(["replace", "./run", "1", "--account", "acct-two"])
        .output()
        .expect("replace --account");
    assert!(
        replace_out.status.success(),
        "{}",
        String::from_utf8_lossy(&replace_out.stderr)
    );

    wait_for("replaced agent submitted using acct-two", || {
        swarm.package.join("acct2-judging").exists()
    });
    {
        let tokens = seen_tokens.lock().expect("lock tokens");
        assert_eq!(
            tokens.as_slice(),
            ["Bearer sk-acct-one", "Bearer sk-acct-two"]
        );
    }

    let stop_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .current_dir(&swarm.root)
        .args(["stop", "./run"])
        .output()
        .expect("smenos stop");
    assert!(
        stop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&stop_out.stdout),
        format!("smenos: stopping run {}\n", swarm.run.display())
    );
    std::fs::write(swarm.package.join("open-acct2"), "").expect("open acct2");

    let run_finished = finished(child);
    assert!(
        run_finished.status.success(),
        "{}",
        String::from_utf8_lossy(&run_finished.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_finished.stdout),
        "smenos: the run ended: interrupted\n"
    );
    assert_eq!(swarm.end()["reason"], "interrupted");

    let drain_stop = Swarm::new(&[r#"echo "3" > answer; submit answer; idle"#])
        .judge_json(json!({
            "sandbox": "none",
            "command": r#"if [ -e "$PACKAGE/judge-limit" ]; then
  python3 -c 'import os,socket; p=os.environ["SMENOS_PROXY_SOCKET"]; os.chdir(os.path.dirname(p)); s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM); s.connect("./"+os.path.basename(p)); s.sendall(b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"); s.recv(4096); s.close()'
  echo quota >&2
  exit 3
fi
touch "$PACKAGE/started-drain-gate"
until [ -e "$PACKAGE/open-drain-gate" ]; do sleep 0.02; done
echo '{"status":"valid","score":3,"feedback":"ok"}'"#,
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 60,
            "memory_bytes": 67108864,
        }))
        .enable_judge_limit();
    std::fs::write(drain_stop.package.join("judge-limit"), "1").expect("arm judge limit");
    drain_stop.ended("judge_usage_limit");
    std::fs::remove_file(drain_stop.package.join("judge-limit")).expect("disarm judge limit");

    let drain_child = drain_stop.start("drain");
    wait_for("drain judge started and control.sock ready", || {
        drain_stop.package.join("started-drain-gate").exists()
            && drain_stop.run.join("control.sock").exists()
    });
    let stop_drain_out = drain_stop.command("stop").output().expect("stop drain");
    assert!(
        stop_drain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_drain_out.stderr)
    );
    std::fs::write(drain_stop.package.join("open-drain-gate"), "").expect("open drain gate");
    let drain_finished = finished(drain_child);
    assert!(
        drain_finished.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_finished.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain_finished.stdout),
        "smenos: the run ended: interrupted\n"
    );
}

#[test]
fn scaffolded_judges_reject_control_chars_nul_and_huge_ints_as_invalid_not_fault() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("canonical tmpdir")
        .join(format!(
            "scaffold-judge-edge-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
    let _ = std::fs::remove_dir_all(&root);
    let cfg_dir = root.join("cfg");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir cfg");

    let run_smenos = |args: &[&str]| -> Output {
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &cfg_dir)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run smenos")
    };

    let cat_pkg = root.join("cat-pkg");
    let init_cat = run_smenos(&[
        "init-package",
        cat_pkg.to_str().expect("utf8"),
        "--objective",
        "catalog",
    ]);
    assert!(
        init_cat.status.success(),
        "{}",
        String::from_utf8_lossy(&init_cat.stderr)
    );
    let mut cat_manifest: Value =
        serde_json::from_str(&read(&cat_pkg.join("manifest.json"))).expect("parse cat manifest");
    cat_manifest["judge"]["sandbox"] = json!("none");
    std::fs::write(cat_pkg.join("manifest.json"), cat_manifest.to_string())
        .expect("write cat manifest");

    for (label, payload) in [
        ("bel-key", r#"{"key":"bug\u0007bell","summary":"ok"}"#),
        ("del-key", r#"{"key":"bug\u007fdel","summary":"ok"}"#),
        (
            "nul-summary",
            r#"{"key":"auth/bypass","summary":"nul\u0000byte"}"#,
        ),
    ] {
        let sub = root.join(format!("sub-{label}"));
        std::fs::create_dir_all(&sub).expect("mkdir sub");
        std::fs::write(sub.join("finding.json"), payload).expect("write finding");
        let out = run_smenos(&[
            "test-judge",
            cat_pkg.to_str().expect("utf8"),
            sub.to_str().expect("utf8"),
            "--json",
        ]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{label}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse cat verdict");
        assert_eq!(parsed["judge"], "invalid", "{label}: {parsed}");
    }

    let huge_int = format!("1{}", "0".repeat(309));
    for (obj, sub_name, json_body) in [
        (
            "single-direction",
            "sub-single-huge",
            format!("{{\"value\": {huge_int}}}"),
        ),
        (
            "pareto-frontier",
            "sub-pareto-huge",
            format!("{{\"quality\": {huge_int}, \"cost\": 1}}"),
        ),
    ] {
        let pkg = root.join(format!("pkg-{obj}"));
        let init_out = run_smenos(&[
            "init-package",
            pkg.to_str().expect("utf8"),
            "--objective",
            obj,
        ]);
        assert!(
            init_out.status.success(),
            "{}",
            String::from_utf8_lossy(&init_out.stderr)
        );
        let mut manifest: Value =
            serde_json::from_str(&read(&pkg.join("manifest.json"))).expect("parse manifest");
        manifest["judge"]["sandbox"] = json!("none");
        std::fs::write(pkg.join("manifest.json"), manifest.to_string()).expect("write manifest");
        let sub = root.join(sub_name);
        std::fs::create_dir_all(&sub).expect("mkdir sub");
        std::fs::write(sub.join("solution.json"), json_body).expect("write solution");
        let out = run_smenos(&[
            "test-judge",
            pkg.to_str().expect("utf8"),
            sub.to_str().expect("utf8"),
            "--json",
        ]);
        assert_eq!(out.status.code(), Some(1));
        let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse numeric verdict");
        assert_eq!(
            parsed["judge"], "invalid",
            "{obj} huge integer must be invalid, not judge_fault: {parsed}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn check_package_allows_symlink_git_for_sandbox_none_and_check_run_rejects_accounts_brief() {
    let swarm = Swarm::new(&["exit 1"]);
    let ext_git = swarm.root.join("ext-git");
    std::fs::create_dir_all(&ext_git).expect("mkdir ext-git");
    std::os::unix::fs::symlink(&ext_git, swarm.package.join(".git")).expect("symlink .git");

    let pkg_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
        .args(["check"])
        .arg(&swarm.package)
        .output()
        .expect("check package with judge.sandbox=none and symlink .git");
    assert!(
        pkg_out.status.success(),
        "judge.sandbox=none package with symlink .git should pass check: {}",
        String::from_utf8_lossy(&pkg_out.stderr)
    );

    let overlap_swarm = Swarm::new(&["exit 1"]);
    let brief_in_accounts = overlap_swarm
        .root
        .join("smenos-config/accounts/openai/leaked-brief.md");
    std::fs::write(&brief_in_accounts, "secret brief\n").expect("write brief in accounts");
    let overlap_swarm = overlap_swarm.with(
        "agents",
        json!([{ "name": "worker", "count": 1, "brief": &brief_in_accounts }]),
    );
    overlap_swarm.config_write();
    let run_check = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env(
            "SMENOS_CONFIG_DIR",
            overlap_swarm.root.join("smenos-config"),
        )
        .args(["check"])
        .arg(&overlap_swarm.run)
        .output()
        .expect("check run with brief inside accounts");
    assert_eq!(run_check.status.code(), Some(1));
    let err = String::from_utf8_lossy(&run_check.stderr);
    assert!(
        err.contains("overlaps the protected accounts directory"),
        "expected accounts_dir brief overlap error in smenos check <run>, got: {err}"
    );
}

#[test]
fn cli_usage_non_utf8_args_double_dash_equals_and_test_judge_signal_reporting() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let help_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args(["results", "--help"])
        .output()
        .expect("results --help");
    assert!(help_out.status.success());
    let help_text = String::from_utf8_lossy(&help_out.stdout);
    assert!(
        help_text.contains("smenos results <run> [--valid | --invalid | --id <n>] [--json]"),
        "{help_text}"
    );

    let bad_arg = OsStr::from_bytes(b"/tmp/smenos-non-utf8-\xff-arg");
    let non_utf8_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .arg("check")
        .arg(bad_arg)
        .output()
        .expect("check with non-utf8 arg");
    assert_eq!(non_utf8_out.status.code(), Some(1));
    let non_utf8_err = String::from_utf8_lossy(&non_utf8_out.stderr);
    assert!(non_utf8_err.contains("UTF-8"), "{non_utf8_err}");
    assert!(!non_utf8_err.contains("panicked"), "{non_utf8_err}");

    let swarm = Swarm::new(&["exit 1"]);
    let ddeq_check = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args(["check", swarm.package.to_str().expect("utf8"), "--=foo"])
        .output()
        .expect("check --=foo");
    assert_eq!(ddeq_check.status.code(), Some(1));
    let ddeq_check_err = String::from_utf8_lossy(&ddeq_check.stderr);
    assert!(
        !ddeq_check_err.contains("-- does not take a value")
            && !ddeq_check_err.contains("unknown flag \"--\""),
        "{ddeq_check_err}"
    );

    let ddeq_auth = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args(["auth", "login", "openai", "--=foo"])
        .output()
        .expect("auth login --=foo");
    assert_eq!(ddeq_auth.status.code(), Some(1));
    let ddeq_auth_err = String::from_utf8_lossy(&ddeq_auth.stderr);
    assert!(
        !ddeq_auth_err.contains("unknown flag \"--\""),
        "{ddeq_auth_err}"
    );

    let kill_pkg = swarm.root.join("kill-worker-pkg");
    let kill_sub = swarm.root.join("kill-worker-sub");
    std::fs::create_dir_all(&kill_pkg).expect("mkdir kill_pkg");
    std::fs::create_dir_all(&kill_sub).expect("mkdir kill_sub");
    std::fs::write(kill_pkg.join("brief.md"), "Brief.\n").expect("write brief");
    std::fs::write(kill_sub.join("answer"), "1\n").expect("write answer");
    let kill_cmd = r#"python3 -c 'import os, pathlib, signal
pid = os.getpid()
for _ in range(16):
    stat = pathlib.Path(f"/proc/{pid}/stat").read_text()
    ppid = int(stat.rsplit(")", 1)[1].split()[1])
    if ppid <= 1:
        break
    cmd = pathlib.Path(f"/proc/{ppid}/cmdline").read_bytes()
    if b"supervise\x00test-judge" in cmd:
        os.kill(ppid, signal.SIGKILL)
        break
    pid = ppid'"#;
    std::fs::write(
        kill_pkg.join("manifest.json"),
        json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "command": kill_cmd,
                "sandbox": "none",
                "time_limit_seconds": 30,
                "memory_bytes": 67_108_864
            }
        })
        .to_string(),
    )
    .expect("write kill manifest");
    let sig_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
        .args([
            "test-judge",
            kill_pkg.to_str().expect("utf8"),
            kill_sub.to_str().expect("utf8"),
        ])
        .output()
        .expect("run test-judge killed by signal");
    assert_eq!(sig_out.status.code(), Some(1));
    let sig_err = String::from_utf8_lossy(&sig_out.stderr);
    assert!(
        sig_err.contains("test-judge worker ended with") && sig_err.contains("signal"),
        "expected signal diagnostic on stderr, got: {sig_err}"
    );
}

#[test]
fn check_run_uses_effective_referee_and_checks_system_overlap_for_bwrap_judge() {
    let swarm = Swarm::new(&["exit 1"])
        .manifest_json(json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "command": "echo '{\"status\":\"valid\",\"score\":1}'",
                "sandbox": "none",
                "time_limit_seconds": 30,
                "memory_bytes": 67_108_864
            },
            "referee": {
                "command": "echo '{\"action\":\"continue\"}'",
                "sandbox": "bwrap",
                "time_limit_seconds": 15,
                "memory_bytes": 67_108_864
            }
        }))
        .with("sandbox", json!("none"))
        .with("referee", json!("relay"));
    std::fs::create_dir_all(swarm.package.join("judge")).expect("mkdir judge");
    std::fs::create_dir_all(swarm.package.join("referee")).expect("mkdir referee");
    let secret = swarm.package.join("judge/secret.txt");
    std::fs::write(&secret, "secret\n").expect("write secret");
    std::fs::hard_link(&secret, swarm.package.join("referee/hl.txt"))
        .expect("hardlink referee -> judge");
    swarm.config_write();

    let out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", swarm.root.join("smenos-config"))
        .args(["check"])
        .arg(&swarm.run)
        .output()
        .expect("check run overriding bwrap referee with relay");
    assert!(
        out.status.success(),
        "effective referee is relay so bwrap referee bind check must not fail: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let pkg_bwrap_ref = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args(["check"])
        .arg(&swarm.package)
        .output()
        .expect("check package with bwrap referee");
    assert_eq!(pkg_bwrap_ref.status.code(), Some(1));

    let mut manifest: Value =
        serde_json::from_str(&read(&swarm.package.join("manifest.json"))).expect("parse manifest");
    manifest["referee"] = json!("relay");
    std::fs::write(swarm.package.join("manifest.json"), manifest.to_string())
        .expect("write relay manifest");
    let pkg_relay_ref = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args(["check"])
        .arg(&swarm.package)
        .output()
        .expect("check package with relay referee");
    assert!(
        pkg_relay_ref.status.success(),
        "relay manifest referee must not run bwrap referee bind check: {}",
        String::from_utf8_lossy(&pkg_relay_ref.stderr)
    );
}
