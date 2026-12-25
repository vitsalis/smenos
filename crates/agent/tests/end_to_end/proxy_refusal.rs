use super::*;

type ProxyRequests = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>;

struct TestUnixProxy {
    dir: PathBuf,
    socket: PathBuf,
    requests: ProxyRequests,
    active_tunnels: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

enum ProxyMode {
    Forward {
        upstream: String,
        inject_token: String,
    },
    StaticResponse {
        status: String,
        proxy_error: Option<String>,
        body: String,
    },
}

impl TestUnixProxy {
    fn start(upstream: String, inject_token: &str) -> Self {
        Self::start_mode(ProxyMode::Forward {
            upstream,
            inject_token: inject_token.to_owned(),
        })
    }

    fn start_error(status: &str, proxy_error: Option<&str>, body: &str) -> Self {
        Self::start_mode(ProxyMode::StaticResponse {
            status: status.to_owned(),
            proxy_error: proxy_error.map(str::to_owned),
            body: body.to_owned(),
        })
    }

    fn start_mode(mode: ProxyMode) -> Self {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::{Shutdown, TcpStream};
        use std::os::unix::net::UnixListener;
        use std::sync::{Arc, Mutex, atomic::AtomicUsize};

        let dir = std::env::temp_dir().join(format!(
            "smenos-agent-proxy-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create proxy dir");
        let socket = dir.join("p.sock");
        let listener = UnixListener::bind(&socket).expect("bind test proxy unix socket");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let active_tunnels = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&requests);
        let active = Arc::clone(&active_tunnels);
        let mode = Arc::new(mode);
        std::thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(mut client) = incoming else {
                    break;
                };
                let mode = Arc::clone(&mode);
                let seen = Arc::clone(&seen);
                let active = Arc::clone(&active);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(client.try_clone().expect("clone unix"));
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_owned();
                    let path = parts.next().unwrap_or("").to_owned();
                    let mut headers = Vec::new();
                    let mut content_length: usize = 0;
                    let mut incoming_auth: Option<String> = None;
                    loop {
                        let mut header = String::new();
                        if reader.read_line(&mut header).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = header.trim_end_matches(['\r', '\n']);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = trimmed.split_once(':') {
                            let val = value.trim().to_owned();
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = val.parse().unwrap_or(0);
                            } else if name.eq_ignore_ascii_case("authorization") {
                                incoming_auth = Some(val);
                            } else if !name.eq_ignore_ascii_case("host")
                                && !name.eq_ignore_ascii_case("connection")
                            {
                                headers.push((name.to_owned(), val));
                            }
                        }
                    }
                    let mut body = vec![0u8; content_length];
                    if content_length > 0 && reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    seen.lock()
                        .expect("lock requests")
                        .push((format!("{method} {path}"), incoming_auth));
                    match mode.as_ref() {
                        ProxyMode::StaticResponse {
                            status,
                            proxy_error,
                            body,
                        } => {
                            let mut resp = format!("HTTP/1.1 {status}\r\n");
                            if let Some(kind) = proxy_error {
                                resp.push_str(&format!("X-Smenos-Proxy-Error: {kind}\r\n"));
                            }
                            resp.push_str(&format!(
                                "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            ));
                            let _ = client.write_all(resp.as_bytes());
                            let _ = client.flush();
                            let _ = client.shutdown(Shutdown::Both);
                        }
                        ProxyMode::Forward {
                            upstream,
                            inject_token,
                        } => {
                            if method != "POST" || path != "/responses" {
                                let _ = client.write_all(
                                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                return;
                            }
                            let Ok(mut upstream_stream) = TcpStream::connect(upstream) else {
                                let _ = client.write_all(
                                    b"HTTP/1.1 502 Bad Gateway\r\nX-Smenos-Proxy-Error: connection\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                );
                                return;
                            };
                            active.fetch_add(1, Ordering::SeqCst);
                            let mut req = format!(
                                "POST {path} HTTP/1.1\r\nHost: {upstream}\r\nAuthorization: Bearer {inject_token}\r\nContent-Length: {}\r\nConnection: close\r\n",
                                body.len()
                            );
                            for (name, value) in &headers {
                                req.push_str(&format!("{name}: {value}\r\n"));
                            }
                            req.push_str("\r\n");
                            if upstream_stream.write_all(req.as_bytes()).is_ok()
                                && upstream_stream.write_all(&body).is_ok()
                                && upstream_stream.flush().is_ok()
                            {
                                let mut c_read = client.try_clone().expect("clone client");
                                let mut u_write =
                                    upstream_stream.try_clone().expect("clone upstream");
                                let t = std::thread::spawn(move || {
                                    let _ = std::io::copy(&mut c_read, &mut u_write);
                                    let _ = u_write.shutdown(Shutdown::Both);
                                    let _ = c_read.shutdown(Shutdown::Both);
                                });
                                let _ = std::io::copy(&mut upstream_stream, &mut client);
                                let _ = client.shutdown(Shutdown::Both);
                                let _ = upstream_stream.shutdown(Shutdown::Both);
                                let _ = t.join();
                            } else {
                                let _ = client.shutdown(Shutdown::Both);
                                let _ = upstream_stream.shutdown(Shutdown::Both);
                            }
                            active.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                });
            }
        });
        Self {
            dir,
            socket,
            requests,
            active_tunnels,
        }
    }

    fn requests(&self) -> Vec<(String, Option<String>)> {
        self.requests.lock().expect("lock requests").clone()
    }

    fn active_tunnels(&self) -> usize {
        self.active_tunnels.load(Ordering::SeqCst)
    }
}

impl Drop for TestUnixProxy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn agent_works_through_proxy_socket_without_auth_file_for_streaming_and_bash() {
    let run = Run::start(vec![
        stream(&[call(
            "c1",
            "env | grep -i proxy || echo no-proxy-env; echo via-proxy > out.txt",
        )]),
        stream(&[message("Done via proxy.")]),
    ]);
    std::fs::remove_file(run.root.join("auth.json")).expect("remove local auth file");
    let target = run
        .fake
        .base
        .strip_prefix("http://")
        .expect("http fake base")
        .to_owned();
    let proxy = TestUnixProxy::start(target, "host-injected-token");
    run.use_proxy_socket(json!(proxy.socket));

    run.run_to_reply();
    assert_eq!(run.result(), "Done via proxy.");
    assert_eq!(
        std::fs::read_to_string(run.workdir.join("out.txt")).expect("read out.txt"),
        "via-proxy\n"
    );

    let seen = proxy.requests();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter()
            .all(|(line, auth)| line == "POST /responses" && auth.is_none()),
        "agent must send POST /responses with no Authorization header, got {seen:?}"
    );
    let requests = run.fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].header("authorization"),
        "Bearer host-injected-token"
    );
    assert_eq!(
        requests[1].header("authorization"),
        "Bearer host-injected-token"
    );

    let transcript = run.transcript();
    let tool_out = transcript
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .map(output)
        .expect("tool output");
    assert!(tool_out.contains("no-proxy-env"), "{tool_out}");
    assert!(!tool_out.contains("HTTP_PROXY"), "{tool_out}");
    assert!(!tool_out.contains("HTTPS_PROXY"), "{tool_out}");
}

#[test]
fn agent_inside_bwrap_unshare_net_reaches_host_fake_only_via_proxy_socket() {
    use std::net::TcpListener;
    use std::sync::{Arc, atomic::AtomicUsize};

    let forbidden_listener = TcpListener::bind("127.0.0.1:0").expect("bind forbidden");
    let forbidden_port = forbidden_listener
        .local_addr()
        .expect("forbidden addr")
        .port();
    let forbidden_hits = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&forbidden_hits);
    std::thread::spawn(move || {
        for incoming in forbidden_listener.incoming() {
            if incoming.is_err() {
                break;
            }
            hits.fetch_add(1, Ordering::SeqCst);
        }
    });

    let probe_cmd = format!(
        "python3 -c 'import socket; \
         r = []; \
         [r.append((h, p, (lambda s: (s.settimeout(1.0), s.connect((h, p))) )(socket.socket()))) for h, p in [(\"127.0.0.1\", {forbidden_port}), (\"1.1.1.1\", 443)]]' \
         2>&1 || echo direct-blocked"
    );
    let run = Run::start(vec![
        stream(&[call("c1", &probe_cmd)]),
        stream(&[message("Isolated success.")]),
    ]);
    std::fs::remove_file(run.root.join("auth.json")).expect("remove local auth file");
    let target = run
        .fake
        .base
        .strip_prefix("http://")
        .expect("http fake base")
        .to_owned();
    let proxy = TestUnixProxy::start(target, "bwrap-host-token");
    run.use_proxy_socket(json!("/run/smenos-proxy.sock"));

    let agent_bin = agent_binary().canonicalize().expect("canonical smenos bin");
    let root_canon = run.root.canonicalize().expect("canonical root");
    let session_canon = run.session.canonicalize().expect("canonical session");
    let workdir_canon = run.workdir.canonicalize().expect("canonical workdir");
    run.config_set("workdir", json!(workdir_canon));
    let mut cmd = Command::new("bwrap");
    cmd.args(["--unshare-pid", "--unshare-net", "--die-with-parent"]);
    for dir in ["/usr", "/etc", "/nix/store"] {
        if Path::new(dir).is_dir() {
            cmd.arg("--ro-bind").arg(dir).arg(dir);
        }
    }
    for link in ["/bin", "/sbin", "/lib", "/lib64", "/lib32"] {
        let path = Path::new(link);
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(path).expect("read link");
                cmd.arg("--symlink").arg(target).arg(path);
            } else if meta.is_dir() {
                cmd.arg("--ro-bind").arg(path).arg(path);
            }
        }
    }
    cmd.args(["--proc", "/proc", "--dev", "/dev"])
        .arg("--ro-bind")
        .arg(&agent_bin)
        .arg(&agent_bin)
        .arg("--bind")
        .arg(&root_canon)
        .arg(&root_canon)
        .arg("--bind")
        .arg(&proxy.socket)
        .arg("/run/smenos-proxy.sock")
        .arg("--clearenv")
        .arg("--setenv")
        .arg("PATH")
        .arg("/usr/bin:/bin")
        .arg("--setenv")
        .arg("HOME")
        .arg(root_canon.join("home"))
        .arg("--")
        .arg(&agent_bin)
        .arg("agent")
        .arg("run")
        .arg(&session_canon);
    let output = cmd.output().expect("run bwrap agent");
    assert!(
        output.status.success(),
        "bwrap agent failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(run.result(), "Isolated success.");
    assert_eq!(forbidden_hits.load(Ordering::SeqCst), 0);
    assert_eq!(proxy.requests().len(), 2);
    assert_eq!(
        run.fake.requests()[0].header("authorization"),
        "Bearer bwrap-host-token"
    );
    let tool_out = run
        .transcript()
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .map(super::output)
        .expect("tool output")
        .to_owned();
    assert!(tool_out.contains("direct-blocked"), "{tool_out}");
}

#[test]
fn agent_refuses_blank_missing_non_socket_or_conflicting_proxy_socket_and_auth_file() {
    let both = Run::start(vec![]);
    both.config_set("proxy_socket", json!(both.root.join("p.sock")));
    let out = both.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("auth_file and proxy_socket cannot both be set"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let with_auth_base = Run::start(vec![]);
    with_auth_base.config_remove("auth_file");
    with_auth_base.config_set("auth_base", json!("https://auth.openai.com"));
    with_auth_base.config_set("proxy_socket", json!(with_auth_base.root.join("p.sock")));
    let out = with_auth_base.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unknown field `auth_base`"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let neither = Run::start(vec![]);
    neither.config_remove("auth_file");
    let out = neither.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("auth_file is missing"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let blank = Run::start(vec![]);
    blank.use_proxy_socket(json!("   "));
    let out = blank.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("proxy_socket is blank"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let missing = Run::start(vec![]);
    missing.use_proxy_socket(json!(missing.root.join("missing.sock")));
    let out = missing.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("proxy_socket"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let regular = Run::start(vec![]);
    let regular_file = regular.root.join("not-a-socket");
    std::fs::write(&regular_file, "hello").expect("write regular file");
    regular.use_proxy_socket(json!(regular_file));
    let out = regular.run();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("not a Unix socket"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn agent_fails_fast_on_proxy_403_and_respects_proxy_error_headers() {
    let run = Run::start(vec![]);
    let proxy = TestUnixProxy::start_error("403 Forbidden", None, "");
    run.use_proxy_socket(json!(proxy.socket));
    run.config_set("retries", json!(4));

    let out = run.run();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("403"), "{stderr}");
    assert!(
        !run.events().contains(&"retry".to_owned()),
        "expected fail-fast with zero retries, got {:?}",
        run.events()
    );
    assert!(run.fake.requests().is_empty());

    let fatal_run = Run::start(vec![]);
    let fatal_proxy =
        TestUnixProxy::start_error("401 Unauthorized", Some("fatal"), "login expired on host");
    fatal_run.use_proxy_socket(json!(fatal_proxy.socket));
    fatal_run.config_set("retries", json!(4));

    let out = fatal_run.run();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("login expired on host"), "{stderr}");
    assert!(!fatal_run.events().contains(&"retry".to_owned()));

    let retry_run = Run::start(vec![]);
    let retry_proxy = TestUnixProxy::start_error(
        "503 Service Unavailable",
        Some("retry"),
        "refresh answered 503",
    );
    retry_run.use_proxy_socket(json!(retry_proxy.socket));
    retry_run.config_set("retries", json!(2));
    retry_run.config_set("retry_wait_seconds", json!(0));

    let out = retry_run.run();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("gave up after 2 retries"), "{stderr}");
    assert_eq!(
        retry_run
            .events()
            .iter()
            .filter(|e| e.as_str() == "retry")
            .count(),
        2
    );

    let redir_run = Run::start(vec![]);
    let redir_proxy =
        TestUnixProxy::start_error("302 Found\r\nLocation: http://127.0.0.1:9/steal", None, "");
    redir_run.use_proxy_socket(json!(redir_proxy.socket));
    redir_run.config_set("retries", json!(3));

    let out = redir_run.run();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("the model API answered 302"), "{stderr}");
    assert!(!redir_run.events().contains(&"retry".to_owned()));
    assert_eq!(redir_proxy.requests().len(), 1);
}

#[test]
fn agent_proxy_bridge_tears_down_stalled_tunnel_on_timeout() {
    let run = Run::start_with(
        vec![Answer::Stall(vec![]), stream(&[message("Recovered.")])],
        LOGIN_LIFETIME_SECONDS,
        1,
    );
    let target = run
        .fake
        .base
        .strip_prefix("http://")
        .expect("http fake base")
        .to_owned();
    let proxy = TestUnixProxy::start(target, "host-token");
    run.use_proxy_socket(json!(proxy.socket));

    run.run_to_reply();
    assert_eq!(run.result(), "Recovered.");
    assert!(run.events().contains(&"retry".to_owned()));
    wait_for("stalled proxy tunnel to tear down", || {
        proxy.active_tunnels() == 0
    });
}

#[test]
fn fresh_transcript_rejections_record_end_reason_rejected_across_providers() {
    for status in [400, 413, 422] {
        let run = Run::start(vec![Answer::Status(
            status,
            json!({ "error": { "message": format!("bad {status}") } }),
        )]);
        let output = run.run();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(run.fake.requests().len(), 1);
        let journal = run.journal();
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0]["event"], "end");
        assert_eq!(journal[0]["reason"], "rejected");
        assert!(
            journal[0]["error"]
                .as_str()
                .expect("error string")
                .contains(&format!("status {status}")),
            "{}",
            journal[0]
        );
    }

    let openai_stream = Run::start(vec![Answer::Stream(vec![refused_in_stream()])]);
    let output = openai_stream.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(openai_stream.fake.requests().len(), 1);
    let journal = openai_stream.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "rejected");

    let mid_run_then_fresh = Run::start(vec![
        stream(&[call("c1", "echo one")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    let output = mid_run_then_fresh.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(mid_run_then_fresh.fake.requests().len(), 4);
    assert_eq!(
        mid_run_then_fresh.events(),
        ["model", "tool", "rejected", "rejected", "end"]
    );
    let end = mid_run_then_fresh.journal().pop().expect("end event");
    assert_eq!(end["reason"], "rejected");

    let anthropic_http = start_anthropic(
        vec![Answer::Status(
            400,
            json!({ "type": "error", "error": { "type": "invalid_request_error", "message": "bad model" } }),
        )],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = anthropic_http.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(anthropic_http.fake.requests().len(), 1);
    let journal = anthropic_http.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "rejected");

    let anthropic_sse = start_anthropic(
        vec![anthropic_stream(vec![json!({
            "type": "error",
            "error": { "type": "invalid_request_error", "message": "bad prompt" },
        })])],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = anthropic_sse.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(anthropic_sse.fake.requests().len(), 1);
    let journal = anthropic_sse.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "rejected");

    let openrouter_http = start_openrouter(
        vec![Answer::Status(
            422,
            json!({ "error": { "message": "invalid openrouter model" } }),
        )],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = openrouter_http.run();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(openrouter_http.fake.requests().len(), 1);
    let journal = openrouter_http.journal();
    assert_eq!(journal.len(), 1);
    assert_eq!(journal[0]["event"], "end");
    assert_eq!(journal[0]["reason"], "rejected");

    let transient = Run::start(vec![
        Answer::Status(500, json!({ "error": { "message": "server error" } })),
        Answer::Status(500, json!({ "error": { "message": "server error" } })),
    ]);
    transient.config_set("retries", json!(1));
    transient.config_set("retry_wait_seconds", json!(0));
    let output = transient.run();
    assert_eq!(output.status.code(), Some(1));
    let end = transient.journal().pop().expect("end event");
    assert_eq!(end["reason"], "failed");

    let unauthorized = Run::start(vec![Answer::Status(
        401,
        json!({ "error": { "message": "bad token" } }),
    )]);
    let output = unauthorized.run();
    assert_eq!(output.status.code(), Some(1));
    let end = unauthorized.journal().pop().expect("end event");
    assert_eq!(end["reason"], "failed");
}

#[test]
fn refusal_rollback_stubs_only_last_turn_outputs_and_preserves_prefix_inbox_and_session_id_across_providers()
 {
    let flagged_cmd =
        "cat flagged.txt; printf 'inbox notice' > \"$SMENOS_SESSION/inbox/01-note.md\"";

    let openai = Run::start(vec![
        stream(&[call("c1", "printf 'turn-one-ok\\n'")]),
        stream(&[call("c2", flagged_cmd)]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Recovered via rollback.")]),
    ]);
    std::fs::write(
        openai.workdir.join("flagged.txt"),
        "flagged-secret-payload\n",
    )
    .expect("write flagged fixture");
    openai.run_to_reply();
    assert_eq!(openai.result(), "Recovered via rollback.");
    let requests = openai.fake.requests();
    assert_eq!(requests.len(), 4);
    let session_id = requests[0].header("session_id").to_owned();
    let cache_key = requests[0].json()["prompt_cache_key"]
        .as_str()
        .expect("prompt_cache_key")
        .to_owned();
    for request in &requests {
        assert_eq!(request.header("session_id"), session_id);
        assert_eq!(request.json()["prompt_cache_key"], cache_key);
    }
    let inputs = openai.inputs();
    assert_eq!(inputs[3].len(), inputs[2].len());
    assert_eq!(inputs[3].len(), 6);
    assert_eq!(inputs[3][0], user(TASK));
    assert_eq!(inputs[3][1]["call_id"], "c1");
    assert!(output(&inputs[3][2]).starts_with("turn-one-ok\n[exit 0, "));
    assert_eq!(inputs[3][3]["call_id"], "c2");
    assert_eq!(output(&inputs[3][4]), ROLLBACK_OUTPUT_STUB);
    assert_eq!(inputs[3][5], user("inbox notice"));
    assert!(!requests[3].body.contains("flagged-secret-payload"));
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert!(!requests[3].body.contains("cyber_policy"));
    assert_eq!(kept_transcripts(&openai), ["2.json"]);
    assert_eq!(kept_transcript(&openai, 2), inputs[2]);
    assert!(output(&kept_transcript(&openai, 2)[4]).contains("flagged-secret-payload"));
    let rejected_event = openai
        .journal()
        .into_iter()
        .find(|event| event["event"] == "rejected")
        .expect("rejected event");
    assert_eq!(rejected_event["action"], "rollback");
    assert_eq!(rejected_event["turn"], 2);
    assert_eq!(rejected_event["kept"], "transcripts/2.json");
    assert_eq!(rejected_event["error"], refused_in_stream().to_string());

    let anthropic_err = json!({
        "type": "error",
        "error": { "type": "invalid_request_error", "message": REFUSED_MESSAGE },
    });
    let anthropic = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "bash",
                    "input": { "command": "printf 'turn-one-ok\\n'" },
                })],
                "tool_use",
                30,
                0,
                0,
                10,
            )),
            anthropic_stream(anthropic_reply_events(
                &[
                    json!({ "type": "thinking", "thinking": "Inspecting.", "signature": "sig-2" }),
                    json!({
                        "type": "tool_use",
                        "id": "toolu_2",
                        "name": "bash",
                        "input": { "command": flagged_cmd },
                    }),
                ],
                "tool_use",
                50,
                0,
                20,
                15,
            )),
            Answer::Status(400, anthropic_err.clone()),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Recovered via rollback." })],
                "end_turn",
                40,
                0,
                30,
                10,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    std::fs::write(
        anthropic.workdir.join("flagged.txt"),
        "flagged-secret-payload\n",
    )
    .expect("write flagged fixture");
    anthropic.run_to_reply();
    assert_eq!(anthropic.result(), "Recovered via rollback.");
    let requests = anthropic.fake.requests();
    assert_eq!(requests.len(), 4);
    let post_rollback_messages = requests[3].json()["messages"]
        .as_array()
        .expect("anthropic messages")
        .clone();
    assert_eq!(post_rollback_messages.len(), 5);
    assert_eq!(post_rollback_messages[0], anthropic_user(TASK));
    assert_eq!(post_rollback_messages[1]["content"][0]["id"], "toolu_1");
    assert!(
        post_rollback_messages[2]["content"][0]["content"]
            .as_str()
            .expect("turn 1 tool_result")
            .starts_with("turn-one-ok\n[exit 0, ")
    );
    assert_eq!(post_rollback_messages[3]["content"][0]["type"], "thinking");
    assert_eq!(post_rollback_messages[3]["content"][1]["id"], "toolu_2");
    let merged_turn2_user = post_rollback_messages[4]["content"]
        .as_array()
        .expect("merged turn 2 user content");
    assert_eq!(merged_turn2_user.len(), 2);
    assert_eq!(merged_turn2_user[0]["type"], "tool_result");
    assert_eq!(merged_turn2_user[0]["tool_use_id"], "toolu_2");
    assert_eq!(merged_turn2_user[0]["content"], ROLLBACK_OUTPUT_STUB);
    assert_eq!(merged_turn2_user[1]["text"], "inbox notice");
    assert!(!requests[3].body.contains("flagged-secret-payload"));
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert_eq!(kept_transcripts(&anthropic), ["2.json"]);
    let kept_anthropic = kept_transcript(&anthropic, 2);
    assert!(
        kept_anthropic[4]["content"][0]["content"]
            .as_str()
            .expect("kept anthropic tool_result")
            .contains("flagged-secret-payload")
    );
    let rejected_event = anthropic
        .journal()
        .into_iter()
        .find(|event| event["event"] == "rejected")
        .expect("rejected event");
    assert_eq!(rejected_event["action"], "rollback");
    assert_eq!(rejected_event["turn"], 2);
    assert_eq!(rejected_event["kept"], "transcripts/2.json");
    assert_eq!(
        rejected_event["error"],
        format!("status 400: {anthropic_err}")
    );

    let openrouter_err = json!({ "error": { "message": REFUSED_MESSAGE } });
    let openrouter = start_openrouter(
        vec![
            openrouter_tool_call_reply("call_1", "printf 'turn-one-ok\\n'"),
            openrouter_tool_call_reply("call_2", flagged_cmd),
            Answer::Status(400, openrouter_err.clone()),
            openrouter_text_reply("Recovered via rollback.", 30, Some(15), 10),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    std::fs::write(
        openrouter.workdir.join("flagged.txt"),
        "flagged-secret-payload\n",
    )
    .expect("write flagged fixture");
    openrouter.run_to_reply();
    assert_eq!(openrouter.result(), "Recovered via rollback.");
    let requests = openrouter.fake.requests();
    assert_eq!(requests.len(), 4);
    let post_rollback_messages = requests[3].json()["messages"]
        .as_array()
        .expect("openrouter messages")
        .clone();
    assert_eq!(post_rollback_messages.len(), 7);
    assert_eq!(post_rollback_messages[0]["role"], "system");
    assert_eq!(post_rollback_messages[1], openrouter_user(TASK));
    assert_eq!(post_rollback_messages[2]["tool_calls"][0]["id"], "call_1");
    assert!(
        post_rollback_messages[3]["content"]
            .as_str()
            .expect("turn 1 tool content")
            .starts_with("turn-one-ok\n[exit 0, ")
    );
    assert_eq!(post_rollback_messages[4]["tool_calls"][0]["id"], "call_2");
    assert_eq!(post_rollback_messages[5]["role"], "tool");
    assert_eq!(post_rollback_messages[5]["tool_call_id"], "call_2");
    assert_eq!(post_rollback_messages[5]["content"], ROLLBACK_OUTPUT_STUB);
    assert_eq!(post_rollback_messages[6], openrouter_user("inbox notice"));
    assert!(!requests[3].body.contains("flagged-secret-payload"));
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert_eq!(kept_transcripts(&openrouter), ["2.json"]);
    assert!(
        kept_transcript(&openrouter, 2)[4]["content"]
            .as_str()
            .expect("kept openrouter tool content")
            .contains("flagged-secret-payload")
    );
    let rejected_event = openrouter
        .journal()
        .into_iter()
        .find(|event| event["event"] == "rejected")
        .expect("rejected event");
    assert_eq!(rejected_event["action"], "rollback");
    assert_eq!(rejected_event["turn"], 2);
    assert_eq!(rejected_event["kept"], "transcripts/2.json");
    assert_eq!(
        rejected_event["error"],
        format!("status 400: {openrouter_err}")
    );
}

#[test]
fn refusal_escalates_from_rollback_to_neutral_reset_to_fresh_rejected_across_providers() {
    let openai = Run::start(vec![
        stream(&[call("c1", "printf 'sensitive-output\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    let result = openai.run();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains(REFUSED_MESSAGE));
    let requests = openai.fake.requests();
    assert_eq!(requests.len(), 4);
    let session_id = requests[0].header("session_id").to_owned();
    let cache_key = requests[0].json()["prompt_cache_key"]
        .as_str()
        .expect("prompt_cache_key")
        .to_owned();
    for request in &requests {
        assert_eq!(request.header("session_id"), session_id);
        assert_eq!(request.json()["prompt_cache_key"], cache_key);
    }
    let inputs = openai.inputs();
    assert_eq!(output(&inputs[2][2]), ROLLBACK_OUTPUT_STUB);
    assert_eq!(inputs[3], vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert!(!requests[3].body.contains("transcripts/"));
    assert_eq!(kept_transcripts(&openai), ["1-2.json", "1.json"]);
    assert_eq!(kept_transcript_named(&openai, "1.json"), inputs[1]);
    assert_eq!(kept_transcript_named(&openai, "1-2.json"), inputs[2]);
    assert_eq!(
        openai.events(),
        ["model", "tool", "rejected", "rejected", "end"]
    );
    let journal = openai.journal();
    assert_eq!(journal[2]["action"], "rollback");
    assert_eq!(journal[2]["turn"], 1);
    assert_eq!(journal[2]["kept"], "transcripts/1.json");
    assert_eq!(journal[3]["action"], "reset");
    assert_eq!(journal[3]["turn"], 1);
    assert_eq!(journal[3]["kept"], "transcripts/1-2.json");
    assert_eq!(journal[4]["event"], "end");
    assert_eq!(journal[4]["reason"], "rejected");
    assert_eq!(
        openai.transcript(),
        vec![user(TASK), user(NEUTRAL_RESET_NOTE)]
    );

    let openai_recover = Run::start(vec![
        stream(&[call("c1", "printf 'sensitive-output\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Recovered after neutral reset.")]),
    ]);
    openai_recover.run_to_reply();
    assert_eq!(openai_recover.result(), "Recovered after neutral reset.");
    assert_eq!(kept_transcripts(&openai_recover), ["1-2.json", "1.json"]);
    assert_eq!(
        openai_recover.events(),
        ["model", "tool", "rejected", "rejected", "model", "end"]
    );

    let anthropic_err = json!({
        "type": "error",
        "error": { "type": "invalid_request_error", "message": REFUSED_MESSAGE },
    });
    let anthropic = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({
                    "type": "tool_use",
                    "id": "toolu_1",
                    "name": "bash",
                    "input": { "command": "printf 'sensitive-output\\n'" },
                })],
                "tool_use",
                30,
                0,
                0,
                10,
            )),
            Answer::Status(400, anthropic_err.clone()),
            Answer::Status(400, anthropic_err.clone()),
            Answer::Status(400, anthropic_err),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    let output = anthropic.run();
    assert_eq!(output.status.code(), Some(1));
    let requests = anthropic.fake.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[3].json()["messages"],
        json!([{
            "role": "user",
            "content": [
                { "type": "text", "text": TASK },
                { "type": "text", "text": NEUTRAL_RESET_NOTE },
            ],
        }])
    );
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert_eq!(kept_transcripts(&anthropic), ["1-2.json", "1.json"]);
    let journal = anthropic.journal();
    assert_eq!(journal[2]["action"], "rollback");
    assert_eq!(journal[2]["kept"], "transcripts/1.json");
    assert_eq!(journal[3]["action"], "reset");
    assert_eq!(journal[3]["kept"], "transcripts/1-2.json");
    assert_eq!(journal[4]["reason"], "rejected");

    let openrouter_err = json!({ "error": { "message": REFUSED_MESSAGE } });
    let openrouter = start_openrouter(
        vec![
            openrouter_tool_call_reply("call_1", "printf 'sensitive-output\\n'"),
            Answer::Status(422, openrouter_err.clone()),
            Answer::Status(422, openrouter_err.clone()),
            Answer::Status(422, openrouter_err),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    let output = openrouter.run();
    assert_eq!(output.status.code(), Some(1));
    let requests = openrouter.fake.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        requests[3].json()["messages"],
        json!([
            { "role": "system", "content": PROMPT },
            openrouter_user(TASK),
            openrouter_user(NEUTRAL_RESET_NOTE),
        ])
    );
    assert!(!requests[3].body.contains(REFUSED_MESSAGE));
    assert_eq!(kept_transcripts(&openrouter), ["1-2.json", "1.json"]);
    let journal = openrouter.journal();
    assert_eq!(journal[2]["action"], "rollback");
    assert_eq!(journal[2]["kept"], "transcripts/1.json");
    assert_eq!(journal[3]["action"], "reset");
    assert_eq!(journal[3]["kept"], "transcripts/1-2.json");
    assert_eq!(journal[4]["reason"], "rejected");
}

#[test]
fn non_tool_output_turn_refusal_skips_rollback_directly_to_neutral_reset() {
    let openai = Run::start(vec![
        stream(&[message("Step 1 done.")]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Done after direct reset.")]),
    ]);
    openai.run_to_reply();
    std::fs::write(openai.session.join("inbox/01-continue.md"), "Continue.").expect("write inbox");
    openai.run_to_reply();
    assert_eq!(openai.result(), "Done after direct reset.");
    let inputs = openai.inputs();
    assert_eq!(inputs.len(), 3);
    assert_eq!(inputs[2], vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
    assert_eq!(kept_transcripts(&openai), ["1.json"]);
    let rejected: Vec<Value> = openai
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "rejected")
        .collect();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["action"], "reset");
    assert_eq!(rejected[0]["kept"], "transcripts/1.json");

    let anthropic = start_anthropic(
        vec![
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Step 1 done." })],
                "end_turn",
                20,
                0,
                0,
                5,
            )),
            Answer::Status(
                400,
                json!({ "type": "error", "error": { "type": "invalid_request_error", "message": "refused" } }),
            ),
            anthropic_stream(anthropic_reply_events(
                &[json!({ "type": "text", "text": "Done after direct reset." })],
                "end_turn",
                20,
                0,
                0,
                5,
            )),
        ],
        json!({ "api_key": "sk-ant-api03-fixture" }),
    );
    anthropic.run_to_reply();
    std::fs::write(anthropic.session.join("inbox/01-continue.md"), "Continue.")
        .expect("write inbox");
    anthropic.run_to_reply();
    assert_eq!(anthropic.result(), "Done after direct reset.");
    let rejected: Vec<Value> = anthropic
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "rejected")
        .collect();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["action"], "reset");
    assert_eq!(kept_transcripts(&anthropic), ["1.json"]);

    let openrouter = start_openrouter(
        vec![
            openrouter_text_reply("Step 1 done.", 20, Some(0), 5),
            Answer::Status(400, json!({ "error": { "message": "refused" } })),
            openrouter_text_reply("Done after direct reset.", 20, Some(0), 5),
        ],
        json!({ "api_key": "sk-or-v1-fixture" }),
    );
    openrouter.run_to_reply();
    std::fs::write(openrouter.session.join("inbox/01-continue.md"), "Continue.")
        .expect("write inbox");
    openrouter.run_to_reply();
    assert_eq!(openrouter.result(), "Done after direct reset.");
    let rejected: Vec<Value> = openrouter
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "rejected")
        .collect();
    assert_eq!(rejected.len(), 1);
    assert_eq!(rejected[0]["action"], "reset");
    assert_eq!(kept_transcripts(&openrouter), ["1.json"]);
}

#[test]
fn refusals_max_exhaustion_resets_transcript_before_exiting_so_restart_never_resends_refused_transcript()
 {
    let run = Run::start(vec![
        stream(&[call("c1", "printf 'bad-turn-1\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Recovered on restart.")]),
    ]);
    run.config_set("refusals_max", json!(1));
    let first = run.run();
    assert_eq!(first.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(stderr.contains("gave up after 1 refused transcripts: "));
    assert_eq!(run.transcript(), vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
    assert_eq!(kept_transcripts(&run), ["1-2.json", "1.json"]);
    let journal = run.journal();
    assert_eq!(
        run.events(),
        ["model", "tool", "rejected", "rejected", "end"]
    );
    assert_eq!(journal[2]["action"], "rollback");
    assert_eq!(journal[3]["action"], "reset");
    assert_eq!(journal[3]["kept"], "transcripts/1-2.json");
    assert_eq!(journal[4]["reason"], "failed");

    run.run_to_reply();
    assert_eq!(run.result(), "Recovered on restart.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 4);
    assert_eq!(inputs[3], vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);

    let fresh_rejected_on_restart = Run::start(vec![
        stream(&[call("c1", "printf 'bad-turn-1\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Stream(vec![refused_in_stream()]),
    ]);
    fresh_rejected_on_restart.config_set("refusals_max", json!(1));
    let first = fresh_rejected_on_restart.run();
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(
        fresh_rejected_on_restart.transcript(),
        vec![user(TASK), user(NEUTRAL_RESET_NOTE)]
    );
    let second = fresh_rejected_on_restart.run();
    assert_eq!(second.status.code(), Some(1));
    let end = fresh_rejected_on_restart
        .journal()
        .pop()
        .expect("end event");
    assert_eq!(end["reason"], "rejected");
    assert_eq!(
        kept_transcripts(&fresh_rejected_on_restart),
        ["1-2.json", "1.json"]
    );

    let across_turns = Run::start(vec![
        stream(&[call("c1", "printf 'turn-1\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[call("c2", "printf 'turn-2\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Clean restart.")]),
    ]);
    across_turns.config_set("refusals_max", json!(1));
    let first = across_turns.run();
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(
        across_turns.transcript(),
        vec![user(TASK), user(NEUTRAL_RESET_NOTE)]
    );
    assert_eq!(kept_transcripts(&across_turns), ["1.json", "2.json"]);
    across_turns.run_to_reply();
    assert_eq!(across_turns.result(), "Clean restart.");
    assert_eq!(
        across_turns.inputs()[4],
        vec![user(TASK), user(NEUTRAL_RESET_NOTE)]
    );
}

#[test]
fn rolled_back_phase_persists_across_restart_and_escalates_directly_to_reset() {
    let run = Run::start(vec![
        stream(&[call("c1", "printf 'payload\\n'")]),
        Answer::Stream(vec![refused_in_stream()]),
        Answer::Status(503, json!({ "error": { "message": "temporary outage" } })),
        Answer::Stream(vec![refused_in_stream()]),
        stream(&[message("Done after persisted escalation.")]),
    ]);
    run.config_set("retries", json!(0));
    let first = run.run();
    assert_eq!(first.status.code(), Some(1));
    assert_eq!(kept_transcripts(&run), ["1.json"]);
    let state: Value = serde_json::from_slice(
        &std::fs::read(run.session.join("state/state.json")).expect("read state"),
    )
    .expect("state json");
    assert_eq!(state["phase"], json!({ "kind": "rolled_back" }));

    run.run_to_reply();
    assert_eq!(run.result(), "Done after persisted escalation.");
    let inputs = run.inputs();
    assert_eq!(inputs.len(), 5);
    assert_eq!(output(&inputs[3][2]), ROLLBACK_OUTPUT_STUB);
    assert_eq!(inputs[4], vec![user(TASK), user(NEUTRAL_RESET_NOTE)]);
    assert_eq!(kept_transcripts(&run), ["1-2.json", "1.json"]);
    let rejected: Vec<Value> = run
        .journal()
        .into_iter()
        .filter(|event| event["event"] == "rejected")
        .collect();
    assert_eq!(rejected.len(), 2);
    assert_eq!(rejected[0]["action"], "rollback");
    assert_eq!(rejected[1]["action"], "reset");
}

#[test]
fn corrupt_state_phase_last_accepted_len_past_accepted_is_rejected_cleanly() {
    let run = Run::start(vec![stream(&[message("Initial.")])]);
    run.run_to_reply();
    let state_path = run.session.join("state/state.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&state_path).expect("read state"))
        .expect("state json");
    state["phase"] = json!({ "kind": "active", "last_accepted_len": 999 });
    std::fs::write(&state_path, state.to_string()).expect("write corrupt state");
    let output = run.run();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("last_accepted_len"),
        "expected clear corrupt state error, got: {stderr}"
    );
    assert_eq!(run.fake.requests().len(), 1);
}
