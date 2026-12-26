use super::*;

#[test]
fn under_bwrap_network_is_isolated_and_proxy_enforces_allowlist_and_cleans_up() {
    let allowed = MockHttpServer::start("allowed", true);
    let auth = MockHttpServer::start_json(
        json!({
            "access_token": "refreshed-openai-secret",
            "refresh_token": "next-refresh-token",
            "expires_in": 3600,
        })
        .to_string(),
    );
    let forbidden = MockHttpServer::start("forbidden", false);

    let agent_script = format!(
        r#"
python3 - <<'PY'
import json, socket, os

allowed_port = {allowed_port}
auth_port = {auth_port}
forbidden_port = {forbidden_port}

def try_direct(host, port):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(2.0)
    try:
        s.connect((host, port))
        s.close()
        return "connected"
    except OSError as e:
        s.close()
        return f"err:{{e.errno}}"

def test_local_loopback():
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(1)
    port = srv.getsockname()[1]
    cli = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    cli.connect(("127.0.0.1", port))
    acc, _ = srv.accept()
    cli.sendall(b"ping")
    got = acc.recv(16)
    acc.close()
    cli.close()
    srv.close()
    return got.decode()

def unix_raw(payload):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    try:
        s.sendall(payload)
    except OSError:
        pass
    chunks = []
    while True:
        try:
            data = s.recv(4096)
        except ConnectionResetError:
            break
        if not data:
            break
        chunks.append(data)
    s.close()
    return b"".join(chunks).decode("utf-8", "replace")

mount_dir = ""
with open("/proc/self/mountinfo") as f:
    for line in f:
        parts = line.split()
        if len(parts) >= 5 and parts[4] == "/run/smenos-proxy.sock":
            mount_dir = os.path.basename(os.path.dirname(parts[3]))
            break

auth_visible = os.path.exists(os.environ.get("ROOT", "") + "/auth/auth.json")

allowed_post = unix_raw(
    (
        "POST /responses HTTP/1.1\r\n"
        "Host: 127.0.0.1\r\n"
        "Authorization: Bearer spoofed-evil-token\r\n"
        "Cookie: evil=1\r\n"
        "session_id: sess-42\r\n"
        "Content-Type: application/json\r\n"
        "Content-Length: 14\r\n\r\n"
        '{{"mode":"rev"}}'
    ).encode()
)
wrong_path = unix_raw(
    b"POST /files HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{{}}"
)
wrong_query = unix_raw(
    b"POST /responses?x=1 HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{{}}"
)
wrong_method = unix_raw(
    b"GET /responses HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
)
absolute_url = unix_raw(
    (f"POST http://127.0.0.1:{{allowed_port}}/v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n" + "{{}}").encode()
)
connect_allowed = unix_raw(
    f"CONNECT 127.0.0.1:{{allowed_port}} HTTP/1.1\r\nHost: 127.0.0.1:{{allowed_port}}\r\n\r\n".encode()
)
connect_auth = unix_raw(
    f"CONNECT 127.0.0.1:{{auth_port}} HTTP/1.1\r\nHost: 127.0.0.1:{{auth_port}}\r\n\r\n".encode()
)
connect_forbidden = unix_raw(
    f"CONNECT 127.0.0.1:{{forbidden_port}} HTTP/1.1\r\nHost: 127.0.0.1:{{forbidden_port}}\r\n\r\n".encode()
)
oversized_header = unix_raw(
    b"POST /responses HTTP/1.1\r\nX-Pad: " + (b"a" * 20000) + b"\r\n\r\n"
)

report = {{
    "direct_external": try_direct("1.1.1.1", 443),
    "direct_allowed": try_direct("127.0.0.1", allowed_port),
    "direct_forbidden": try_direct("127.0.0.1", forbidden_port),
    "local_loopback": test_local_loopback(),
    "mount_dir": mount_dir,
    "auth_visible": auth_visible,
    "allowed_post": allowed_post,
    "wrong_path": wrong_path,
    "wrong_query": wrong_query,
    "wrong_method": wrong_method,
    "absolute_url": absolute_url,
    "connect_allowed": connect_allowed,
    "connect_auth": connect_auth,
    "connect_forbidden": connect_forbidden,
    "oversized_header": oversized_header,
    "env_http_proxy": os.environ.get("HTTP_PROXY", ""),
    "env_https_proxy": os.environ.get("HTTPS_PROXY", ""),
}}
with open("report.json", "w") as f:
    json.dump(report, f)
PY
exit 1
"#,
        allowed_port = allowed.port,
        auth_port = auth.port,
        forbidden_port = forbidden.port,
    );

    let swarm = Swarm::new(&[&agent_script]);
    let openai_auth_path = swarm.add_account(
        "openai",
        &json!({
            "provider": "openai-responses",
            "access_token": "expiring-openai-token",
            "refresh_token": "old-refresh-token",
            "client_id": "client-123",
            "expires_at": 1,
            "auth_base": format!("http://127.0.0.1:{}", auth.port),
        })
        .to_string(),
    );
    let swarm = swarm.with("sandbox", json!("bwrap")).with(
        "api_base",
        json!(format!("http://127.0.0.1:{}/v1", allowed.port)),
    );
    swarm.ended_failed("agents_ended");

    let cfg: Value =
        serde_json::from_str(&read(&swarm.run.join("agents/1/config.json"))).expect("agent config");
    assert_eq!(cfg["proxy_socket"], "/run/smenos-proxy.sock");
    assert_eq!(cfg.get("auth_file"), None);
    assert_eq!(cfg.get("auth_base"), None);

    let report: Value =
        serde_json::from_str(&read(&swarm.work(1, "report.json"))).expect("report json");
    assert!(
        report["direct_external"]
            .as_str()
            .expect("str")
            .starts_with("err:"),
        "{report}"
    );
    assert!(
        report["direct_allowed"]
            .as_str()
            .expect("str")
            .starts_with("err:"),
        "{report}"
    );
    assert!(
        report["direct_forbidden"]
            .as_str()
            .expect("str")
            .starts_with("err:"),
        "{report}"
    );
    assert_eq!(report["local_loopback"], "ping");
    assert_eq!(report["auth_visible"], false);
    assert_eq!(report["env_http_proxy"], "");
    assert_eq!(report["env_https_proxy"], "");

    let allowed_post = report["allowed_post"].as_str().expect("str");
    assert!(
        allowed_post.starts_with("HTTP/1.1 200 OK"),
        "{allowed_post}"
    );
    assert!(
        allowed_post.contains(r#"data: {"server":"allowed","part":1}"#)
            && allowed_post.contains(r#"data: {"server":"allowed","part":2}"#),
        "{allowed_post}"
    );

    for field in [
        "wrong_path",
        "wrong_query",
        "wrong_method",
        "absolute_url",
        "connect_allowed",
        "connect_auth",
        "connect_forbidden",
    ] {
        assert!(
            report[field]
                .as_str()
                .expect("str")
                .starts_with("HTTP/1.1 403 Forbidden"),
            "{field}: {report}"
        );
    }
    assert!(
        report["oversized_header"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 431 "),
        "{report}"
    );

    assert_eq!(forbidden.connection_count(), 0);
    let raw = allowed.raw_requests();
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0].0, "POST /v1/responses HTTP/1.1");
    assert_eq!(
        raw[0].1.get("authorization").map(String::as_str),
        Some("Bearer refreshed-openai-secret")
    );
    assert_eq!(
        raw[0].1.get("session_id").map(String::as_str),
        Some("sess-42")
    );
    assert_eq!(raw[0].1.get("cookie"), None);
    assert_eq!(raw[0].2, r#"{"mode":"rev"}"#);

    let auth_reqs = auth.requests();
    assert_eq!(auth_reqs.len(), 1);
    assert_eq!(auth_reqs[0].0, "POST /api/accounts/oauth/token HTTP/1.1");
    assert!(auth_reqs[0].1.contains("refresh_token=old-refresh-token"));

    let rotated: Value = serde_json::from_str(&read(&openai_auth_path)).expect("rotated auth");
    assert_eq!(rotated["access_token"], "refreshed-openai-secret");
    assert_eq!(rotated["refresh_token"], "next-refresh-token");

    let mount_dir = report["mount_dir"].as_str().expect("mount dir");
    assert!(
        mount_dir.starts_with("smenos-proxy-"),
        "expected smenos-proxy-* host dir, got {mount_dir:?}"
    );
    assert!(
        !Path::new("/tmp").join(mount_dir).exists(),
        "proxy socket directory /tmp/{mount_dir} was not cleaned up"
    );
}

#[test]
fn under_bwrap_mixed_provider_roles_enforce_per_agent_proxy_allowlists() {
    let openai_api = MockHttpServer::start("openai-api", false);
    let anthropic_api = MockHttpServer::start("anthropic-api", false);
    let openrouter_api = MockHttpServer::start("openrouter-api", false);

    let probe = r#"
python3 - <<'PY'
import json, socket

def post_path(path):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    s.sendall(
        f"POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer spoofed-token\r\nx-api-key: spoofed-key\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}".encode()
    )
    chunks = []
    while True:
        data = s.recv(4096)
        if not data:
            break
        chunks.append(data)
    s.close()
    raw = b"".join(chunks).decode("utf-8", "replace")
    return raw.split("\r\n", 1)[0]

results = {
    "responses": post_path("/responses"),
    "messages": post_path("/messages"),
    "chat": post_path("/chat/completions"),
}
with open("probe.json", "w") as f:
    json.dump(results, f)
PY
exit 1
"#;

    let swarm = Swarm::new(&[probe, probe, probe]);
    let future_exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        + 3600;
    swarm.add_account(
        "openai",
        &json!({
            "provider": "openai-responses",
            "access_token": "openai-secret-1",
            "refresh_token": "rt-1",
            "client_id": "cid-1",
            "expires_at": future_exp,
        })
        .to_string(),
    );
    swarm.add_account(
        "anthropic",
        r#"{"provider":"anthropic","api_key":"anthropic-secret-2"}"#,
    );
    swarm.add_account(
        "openrouter",
        r#"{"provider":"openrouter","api_key":"openrouter-secret-3"}"#,
    );
    let brief1 = swarm.brief("brief-openai.md", b"OpenAI role.\n");
    let brief2 = swarm.brief("brief-anthropic.md", b"Anthropic role.\n");
    let brief3 = swarm.brief("brief-openrouter.md", b"OpenRouter role.\n");

    let swarm = swarm
        .with("sandbox", json!("bwrap"))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", openai_api.port)),
        )
        .with(
            "agents",
            json!([
                {
                    "name": "openai-role",
                    "brief": brief1,
                },
                {
                    "name": "anthropic-role",
                    "brief": brief2,
                    "provider": "anthropic",
                    "model": "claude-opus-5-5",
                    "api_base": format!("http://127.0.0.1:{}/v1", anthropic_api.port),
                    "max_output_tokens": 4096,
                },
                {
                    "name": "openrouter-role",
                    "brief": brief3,
                    "provider": "openrouter",
                    "model": "deepseek/deepseek-v4.1-flash-1017",
                    "api_base": format!("http://127.0.0.1:{}/api/v1", openrouter_api.port),
                }
            ]),
        );
    swarm.ended_failed("agents_ended");

    let p1: Value =
        serde_json::from_str(&read(&swarm.work(1, "probe.json"))).expect("agent 1 probe");
    assert_eq!(p1["responses"], "HTTP/1.1 200 OK", "{p1}");
    assert_eq!(p1["messages"], "HTTP/1.1 403 Forbidden", "{p1}");
    assert_eq!(p1["chat"], "HTTP/1.1 403 Forbidden", "{p1}");

    let p2: Value =
        serde_json::from_str(&read(&swarm.work(2, "probe.json"))).expect("agent 2 probe");
    assert_eq!(p2["messages"], "HTTP/1.1 200 OK", "{p2}");
    assert_eq!(p2["responses"], "HTTP/1.1 403 Forbidden", "{p2}");
    assert_eq!(p2["chat"], "HTTP/1.1 403 Forbidden", "{p2}");

    let p3: Value =
        serde_json::from_str(&read(&swarm.work(3, "probe.json"))).expect("agent 3 probe");
    assert_eq!(p3["chat"], "HTTP/1.1 200 OK", "{p3}");
    assert_eq!(p3["responses"], "HTTP/1.1 403 Forbidden", "{p3}");
    assert_eq!(p3["messages"], "HTTP/1.1 403 Forbidden", "{p3}");

    assert_eq!(openai_api.requests().len(), 1);
    assert_eq!(
        openai_api.requests()[0].2.as_deref(),
        Some("Bearer openai-secret-1")
    );
    let anth_reqs = anthropic_api.raw_requests();
    assert_eq!(anth_reqs.len(), 1);
    assert_eq!(
        anth_reqs[0].1.get("x-api-key").map(String::as_str),
        Some("anthropic-secret-2")
    );
    assert!(!anth_reqs[0].1.contains_key("authorization"));
    assert_eq!(openrouter_api.requests().len(), 1);
    assert_eq!(
        openrouter_api.requests()[0].2.as_deref(),
        Some("Bearer openrouter-secret-3")
    );
}

#[test]
fn under_bwrap_proxy_hardening_headers_chunking_concurrency_redirects_and_auth_errors() {
    let http_server = MockHttpServer::start("http", false);
    let redirect_target = MockHttpServer::start("redirect-target", false);
    let redirect_server =
        MockHttpServer::start_redirect(format!("http://127.0.0.1:{}/steal", redirect_target.port));

    let agent1_script = r#"
python3 - <<'PY'
import json, socket

def unix_raw(payload):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    try:
        s.sendall(payload)
    except OSError:
        pass
    chunks = []
    while True:
        try:
            data = s.recv(4096)
        except ConnectionResetError:
            break
        if not data:
            break
        chunks.append(data)
    s.close()
    return b"".join(chunks).decode("utf-8", "replace")

def status_line(resp):
    return resp.split("\r\n", 1)[0]

bad_header_name = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nBad Name: v\r\n\r\n"
))
bad_header_nul = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nX-Nul: a\x00b\r\n\r\n"
))
bad_header_cr = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nX-Cr: a\rb\r\n\r\n"
))
dup_cl = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nContent-Length: 4\r\nContent-Length: 4\r\n\r\ntest"
))
non_exact_te = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n"
))
dup_te = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
))
valid_chunked = unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
)
bad_chunk_plus = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n+5\r\nhello\r\n0\r\n\r\n"
))
bad_chunk_lf = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\nhello\r\n0\r\n\r\n"
))
bad_chunk_term = status_line(unix_raw(
    b"POST /responses HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n"
))

holders = []
for _ in range(64):
    h = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    h.settimeout(5.0)
    h.connect("/run/smenos-proxy.sock")
    h.sendall(b"POST /responses")
    holders.append(h)

overflow_status = ""
for _ in range(20):
    resp = unix_raw(b"POST /responses HTTP/1.1\r\nContent-Length: 0\r\n\r\n")
    overflow_status = status_line(resp)
    if "503" in overflow_status:
        break

for h in holders:
    h.close()

recovered_status = ""
for _ in range(50):
    resp = unix_raw(b"POST /responses HTTP/1.1\r\nContent-Length: 2\r\n\r\nok")
    recovered_status = status_line(resp)
    if "200" in recovered_status:
        break

with open("report1.json", "w") as f:
    json.dump({
        "bad_header_name": bad_header_name,
        "bad_header_nul": bad_header_nul,
        "bad_header_cr": bad_header_cr,
        "dup_cl": dup_cl,
        "non_exact_te": non_exact_te,
        "dup_te": dup_te,
        "valid_chunked": valid_chunked,
        "bad_chunk_plus": bad_chunk_plus,
        "bad_chunk_lf": bad_chunk_lf,
        "bad_chunk_term": bad_chunk_term,
        "overflow_status": overflow_status,
        "recovered_status": recovered_status,
    }, f)
PY
exit 1
"#;

    let agent2_script = r#"
python3 - <<'PY'
import json, socket

def unix_raw(payload):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    s.sendall(payload)
    chunks = []
    while True:
        data = s.recv(4096)
        if not data:
            break
        chunks.append(data)
    s.close()
    return b"".join(chunks).decode("utf-8", "replace")

redirect_resp = unix_raw(
    b"POST /messages HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}"
)
with open("report2.json", "w") as f:
    json.dump({"redirect_status": redirect_resp.split("\r\n", 1)[0]}, f)
PY
exit 1
"#;

    let agent3_script = r#"
python3 - <<'PY'
import json, os, socket, time

open("ready3", "w").close()
while not os.path.exists("go3"):
    time.sleep(0.02)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5.0)
s.connect("/run/smenos-proxy.sock")
s.sendall(b"POST /chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}")
chunks = []
while True:
    data = s.recv(4096)
    if not data:
        break
    chunks.append(data)
s.close()
raw = b"".join(chunks).decode("utf-8", "replace")
with open("report3.json", "w") as f:
    json.dump({"auth_err": raw}, f)
PY
exit 1
"#;

    let swarm = Swarm::new(&[agent1_script, agent2_script, agent3_script]);
    let future_exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        + 3600;
    swarm.add_account(
        "openai",
        &json!({
            "provider": "openai-responses",
            "access_token": "valid-host-token",
            "refresh_token": "rt",
            "client_id": "cid",
            "expires_at": future_exp,
        })
        .to_string(),
    );
    swarm.add_account(
        "anthropic",
        r#"{"provider":"anthropic","api_key":"secret-must-not-redirect"}"#,
    );
    let bad_or_auth = swarm.add_account(
        "openrouter",
        r#"{"provider":"openrouter","api_key":"sk-or-initial"}"#,
    );
    let brief1 = swarm.brief("brief1.md", b"Role 1.\n");
    let brief2 = swarm.brief("brief2.md", b"Role 2.\n");
    let brief3 = swarm.brief("brief3.md", b"Role 3.\n");

    let swarm = swarm
        .with("sandbox", json!("bwrap"))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", http_server.port)),
        )
        .with(
            "agents",
            json!([
                {
                    "name": "http-role",
                    "brief": brief1,
                },
                {
                    "name": "redirect-role",
                    "brief": brief2,
                    "provider": "anthropic",
                    "model": "claude-opus-5-5",
                    "api_base": format!("http://127.0.0.1:{}/v1", redirect_server.port),
                    "max_output_tokens": 4096,
                },
                {
                    "name": "bad-auth-role",
                    "brief": brief3,
                    "provider": "openrouter",
                    "model": "deepseek/deepseek-v4.1-flash-1017",
                    "api_base": format!("http://127.0.0.1:{}/api/v1", http_server.port),
                }
            ]),
        );
    let child = swarm.spawn();
    wait_for("agent 3 ready before corrupting openrouter auth", || {
        swarm.work(3, "ready3").exists()
    });
    std::fs::write(
        &bad_or_auth,
        r#"{"api_key":"secret-token-with space","expires_at":1}"#,
    )
    .expect("corrupt bad or auth");
    std::fs::write(swarm.work(3, "go3"), "").expect("release agent 3");
    let out = finished(child);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(swarm.end()["reason"], "agents_ended");

    let r1: Value = serde_json::from_str(&read(&swarm.work(1, "report1.json"))).expect("report1");
    assert_eq!(r1["bad_header_name"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["bad_header_nul"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["bad_header_cr"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["dup_cl"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["non_exact_te"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["dup_te"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert!(
        r1["valid_chunked"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 200 OK"),
        "{r1}"
    );
    assert_eq!(r1["bad_chunk_plus"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["bad_chunk_lf"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(r1["bad_chunk_term"], "HTTP/1.1 400 Bad Request", "{r1}");
    assert_eq!(
        r1["overflow_status"], "HTTP/1.1 503 Service Unavailable",
        "{r1}"
    );
    assert_eq!(r1["recovered_status"], "HTTP/1.1 200 OK", "{r1}");

    let reqs = http_server.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].1, "hello");
    assert_eq!(reqs[0].2.as_deref(), Some("Bearer valid-host-token"));
    assert_eq!(reqs[1].1, "ok");

    let r2: Value = serde_json::from_str(&read(&swarm.work(2, "report2.json"))).expect("report2");
    assert_eq!(r2["redirect_status"], "HTTP/1.1 302 Found", "{r2}");
    assert_eq!(redirect_server.connection_count(), 1);
    assert_eq!(redirect_target.connection_count(), 0);

    let r3: Value = serde_json::from_str(&read(&swarm.work(3, "report3.json"))).expect("report3");
    let auth_err = r3["auth_err"].as_str().expect("auth_err");
    assert!(
        auth_err.starts_with("HTTP/1.1 401 Unauthorized"),
        "{auth_err}"
    );
    assert!(
        auth_err.contains("X-Smenos-Proxy-Error: fatal"),
        "{auth_err}"
    );
    assert!(
        !auth_err.contains("secret-token-with"),
        "secret leaked in error: {auth_err}"
    );
}

#[test]
fn native_allow_host_network_config_validation() {
    let base = Swarm::new(&["exit 1"]);
    let brief = base.brief("scout.md", b"Scout work.\n");

    let top_with_none = Swarm::new(&["exit 1"])
        .with("sandbox", json!("none"))
        .with("allow_host_network", json!(true));
    let error = top_with_none.refused();
    assert!(
        error.contains("allow_host_network: true requires sandbox \"bwrap\""),
        "{error}"
    );
    assert!(!top_with_none.run.join("journal.jsonl").exists());

    let role_with_none = Swarm::new(&["exit 1"]).with("sandbox", json!("none")).with(
        "agents",
        json!([{
            "name": "scout",
            "count": 1,
            "brief": brief,
            "allow_host_network": true,
        }]),
    );
    let error = role_with_none.refused();
    assert!(
        error.contains("agent \"scout\": allow_host_network: true requires sandbox \"bwrap\""),
        "{error}"
    );

    let none_explicit_false = Swarm::new(&["exit 1"])
        .with("sandbox", json!("none"))
        .with("allow_host_network", json!(false));
    let none_brief = none_explicit_false.brief("b.md", b"Work.\n");
    let none_explicit_false = none_explicit_false.with(
        "agents",
        json!([{
            "name": "scout",
            "count": 1,
            "brief": none_brief,
            "allow_host_network": false,
        }]),
    );
    none_explicit_false.ended_failed("agents_ended");
    let cfg: Value =
        serde_json::from_str(&read(&none_explicit_false.run.join("agents/1/config.json")))
            .expect("agent config");
    assert_eq!(cfg.get("allow_host_network"), None);
}

#[test]
fn under_bwrap_native_allow_host_network_preserves_proxy_hides_auth_and_isolates_siblings_and_judge()
 {
    use std::io::Write;
    use std::net::TcpListener;

    let loopback = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let loopback_port = loopback.local_addr().expect("loopback addr").port();
    std::thread::spawn(move || {
        for mut stream in loopback.incoming().flatten() {
            let _ = stream.write_all(b"loopback-ok\n");
        }
    });

    let api_server = MockHttpServer::start("proxy-ok", false);
    let test_pid = std::process::id();

    let probe_script = |submit_answer: bool| -> String {
        let submit_block = if submit_answer {
            r#"
echo 7 > answer
num=$(submit answer)
until results | grep -q "^$num	"; do sleep 0.02; done
"#
        } else {
            ""
        };
        format!(
            r#"
python3 - <<'PY'
import json, os, socket

def try_loopback():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(2.0)
    try:
        s.connect(("127.0.0.1", {loopback_port}))
        data = s.recv(64).decode("utf-8", "replace").strip()
        s.close()
        return f"ok:{{data}}"
    except OSError as e:
        s.close()
        return f"err:{{e.errno}}"

def unix_raw(payload):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    s.sendall(payload)
    chunks = []
    while True:
        try:
            data = s.recv(4096)
        except ConnectionResetError:
            break
        if not data:
            break
        chunks.append(data)
    s.close()
    return b"".join(chunks).decode("utf-8", "replace")

def check_write_ro(path):
    try:
        with open(path, "w") as f:
            f.write("x")
        return "writable"
    except OSError:
        return "blocked"

run = os.environ["SMENOS_RUN"]
me = os.environ["SMENOS_AGENT"]
other = "2" if me == "1" else "1"

proxy_post = unix_raw(
    (
        "POST /responses HTTP/1.1\r\n"
        "Host: 127.0.0.1\r\n"
        "Authorization: Bearer spoofed-token\r\n"
        "Content-Type: application/json\r\n"
        "Content-Length: 2\r\n\r\n"
        "{{}}"
    ).encode()
)
proxy_get = unix_raw(b"GET /responses HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")

report = {{
    "loopback": try_loopback(),
    "proxy_post": proxy_post,
    "proxy_get": proxy_get,
    "auth_visible": os.path.exists("$ROOT/smenos-config/accounts/openai/auth.json"),
    "host_secret_visible": os.path.exists("$ROOT/host-secret.txt"),
    "sees_journal": os.path.exists(os.path.join(run, "journal.jsonl")),
    "sees_traces": os.path.exists(os.path.join(run, "traces")),
    "sees_control_sock": os.path.exists(os.path.join(run, "control.sock")),
    "sees_other_agent": os.path.exists(os.path.join(run, "agents", other)),
    "root_write": check_write_ro("/forged-root-file"),
    "package_write": check_write_ro("/package/forged"),
    "sees_test_pid": os.path.exists("/proc/{test_pid}"),
}}
with open("report.json", "w") as f:
    json.dump(report, f)
PY
{submit_block}
exit 0
"#,
            loopback_port = loopback_port,
            test_pid = test_pid,
            submit_block = submit_block,
        )
    };

    let judge_cmd = format!(
        r#"python3 - <<'PY'
import json, socket
net_ok = False
try:
    s = socket.create_connection(("127.0.0.1", {loopback_port}), timeout=1.0)
    s.close()
    net_ok = True
except OSError:
    pass
with open("answer") as f:
    val = int(f.read().strip())
if net_ok:
    print(json.dumps({{"status": "invalid", "feedback": "judge escaped unshare-net"}}))
else:
    print(json.dumps({{"status": "valid", "score": val, "feedback": "judge-isolated"}}))
PY"#
    );

    let script_with_submit = probe_script(true);
    let script_no_submit = probe_script(false);

    let swarm_a = Swarm::new(&[&script_with_submit, &script_no_submit]);
    swarm_a.add_account(
        "openai",
        &json!({
            "access_token": "host-only-secret-token",
            "refresh_token": "host-refresh",
            "client_id": "client-1",
            "expires_at": 4102444800_u64,
        })
        .to_string(),
    );
    std::fs::write(swarm_a.root.join("host-secret.txt"), "do-not-expose\n")
        .expect("write secret_a");
    let brief_net = swarm_a.brief("net.md", b"Role with host network.\n");
    let brief_iso = swarm_a.brief("iso.md", b"Role without host network.\n");
    let swarm_a = swarm_a
        .judge_json(json!({
            "command": judge_cmd,
            "sandbox": "bwrap",
            "objective": { "kind": "single-direction", "direction": "higher" },
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        }))
        .with("sandbox", json!("bwrap"))
        .with("allow_host_network", json!(true))
        .with("minutes", json!(1.0))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", api_server.port)),
        )
        .with(
            "agents",
            json!([
                {
                    "name": "net-inherited",
                    "count": 1,
                    "brief": brief_net,
                },
                {
                    "name": "isolated-override",
                    "count": 1,
                    "brief": brief_iso,
                    "allow_host_network": false,
                },
            ]),
        );
    swarm_a.ended("agents_finished");

    for agent in [1, 2] {
        let cfg: Value = serde_json::from_str(&read(
            &swarm_a.run.join(format!("agents/{agent}/config.json")),
        ))
        .expect("agent config");
        assert_eq!(cfg["proxy_socket"], "/run/smenos-proxy.sock");
        assert_eq!(cfg.get("auth_file"), None);
        assert_eq!(cfg.get("auth_base"), None);
        assert_eq!(cfg.get("allow_host_network"), None);
    }

    let report_a1: Value =
        serde_json::from_str(&read(&swarm_a.work(1, "report.json"))).expect("report a1");
    assert_eq!(report_a1["loopback"], "ok:loopback-ok", "{report_a1}");
    assert!(
        report_a1["proxy_post"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 200 OK"),
        "{report_a1}"
    );
    assert!(
        report_a1["proxy_get"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 403 Forbidden"),
        "{report_a1}"
    );
    assert_eq!(report_a1["auth_visible"], false, "{report_a1}");
    assert_eq!(report_a1["host_secret_visible"], false, "{report_a1}");
    assert_eq!(report_a1["sees_journal"], false, "{report_a1}");
    assert_eq!(report_a1["sees_traces"], false, "{report_a1}");
    assert_eq!(report_a1["sees_control_sock"], false, "{report_a1}");
    assert_eq!(report_a1["sees_other_agent"], false, "{report_a1}");
    assert_eq!(report_a1["root_write"], "blocked", "{report_a1}");
    assert_eq!(report_a1["package_write"], "blocked", "{report_a1}");
    assert_eq!(report_a1["sees_test_pid"], false, "{report_a1}");

    let report_a2: Value =
        serde_json::from_str(&read(&swarm_a.work(2, "report.json"))).expect("report a2");
    assert!(
        report_a2["loopback"]
            .as_str()
            .expect("str")
            .starts_with("err:"),
        "{report_a2}"
    );
    assert!(
        report_a2["proxy_post"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 200 OK"),
        "{report_a2}"
    );
    assert_eq!(report_a2["auth_visible"], false, "{report_a2}");

    let judged = swarm_a.result("1", 1);
    assert_eq!(judged["verdict"], "valid", "{judged}");
    assert_eq!(judged["feedback"], "judge-isolated", "{judged}");

    let raw_a = api_server.raw_requests();
    assert_eq!(raw_a.len(), 2);
    for req in &raw_a {
        assert_eq!(
            req.1.get("authorization").map(String::as_str),
            Some("Bearer host-only-secret-token")
        );
    }

    let swarm_b = Swarm::new(&[&script_no_submit, &script_no_submit]);
    swarm_b.add_account(
        "openai",
        &json!({
            "access_token": "host-only-secret-b",
            "refresh_token": "host-refresh-b",
            "client_id": "client-b",
            "expires_at": 4102444800_u64,
        })
        .to_string(),
    );
    std::fs::write(swarm_b.root.join("host-secret.txt"), "do-not-expose\n")
        .expect("write secret_b");
    let brief_b1 = swarm_b.brief("optin.md", b"Role opting into host network.\n");
    let brief_b2 = swarm_b.brief("default.md", b"Role with default isolated network.\n");
    let swarm_b = swarm_b
        .with("sandbox", json!("bwrap"))
        .with("minutes", json!(1.0))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", api_server.port)),
        )
        .with(
            "agents",
            json!([
                {
                    "name": "net-optin",
                    "count": 1,
                    "brief": brief_b1,
                    "allow_host_network": true,
                },
                {
                    "name": "default-isolated",
                    "count": 1,
                    "brief": brief_b2,
                },
            ]),
        );
    swarm_b.ended("agents_finished");

    let report_b1: Value =
        serde_json::from_str(&read(&swarm_b.work(1, "report.json"))).expect("report b1");
    assert_eq!(report_b1["loopback"], "ok:loopback-ok", "{report_b1}");
    assert!(
        report_b1["proxy_post"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 200 OK"),
        "{report_b1}"
    );
    assert_eq!(report_b1["auth_visible"], false, "{report_b1}");

    let report_b2: Value =
        serde_json::from_str(&read(&swarm_b.work(2, "report.json"))).expect("report b2");
    assert!(
        report_b2["loopback"]
            .as_str()
            .expect("str")
            .starts_with("err:"),
        "{report_b2}"
    );
    assert!(
        report_b2["proxy_post"]
            .as_str()
            .expect("str")
            .starts_with("HTTP/1.1 200 OK"),
        "{report_b2}"
    );
    assert_eq!(report_b2["auth_visible"], false, "{report_b2}");
}

#[test]
fn real_agent_under_bwrap_allow_host_network_opens_no_tcp_listener_and_uses_unix_proxy() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let loopback = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let loopback_port = loopback.local_addr().expect("loopback addr").port();
    std::thread::spawn(move || {
        for mut stream in loopback.incoming().flatten() {
            let _ = stream.write_all(b"loopback-ok\n");
        }
    });

    let swarm = Swarm::new(&["exit 1"]);
    let auth_path = swarm.add_account(
        "openai",
        &json!({
            "access_token": "real-agent-host-token",
            "refresh_token": "real-agent-refresh",
            "client_id": "real-agent-client",
            "expires_at": 4102444800_u64,
        })
        .to_string(),
    );

    let probe_cmd = format!(
        r#"python3 - <<'PY'
import glob, json, os, socket

def try_loopback():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(2.0)
    try:
        s.connect(("127.0.0.1", {loopback_port}))
        data = s.recv(64).decode("utf-8", "replace").strip()
        s.close()
        return f"ok:{{data}}"
    except OSError as e:
        s.close()
        return f"err:{{e.errno}}"

sandbox_inodes = set()
for link in glob.glob("/proc/[0-9]*/fd/*"):
    try:
        target = os.readlink(link)
    except OSError:
        continue
    if target.startswith("socket:[") and target.endswith("]"):
        sandbox_inodes.add(target[8:-1])

tcp_listeners = []
tcp_sockets = []
for table in ("/proc/net/tcp", "/proc/net/tcp6"):
    if not os.path.exists(table):
        continue
    with open(table) as f:
        for line in f.readlines()[1:]:
            parts = line.split()
            if len(parts) < 10:
                continue
            local_addr, state, inode = parts[1], parts[3], parts[9]
            if inode in sandbox_inodes:
                entry = f"{{table}}:{{local_addr}}:{{state}}"
                tcp_sockets.append(entry)
                if state == "0A":
                    tcp_listeners.append(entry)

report = {{
    "loopback": try_loopback(),
    "tcp_listeners": tcp_listeners,
    "tcp_sockets": tcp_sockets,
    "auth_visible": os.path.exists({auth_path:?}),
}}
with open("agent_net_report.json", "w") as f:
    json.dump(report, f)
print("probe-complete")
PY"#,
        loopback_port = loopback_port,
        auth_path = auth_path.display().to_string(),
    );

    let sse_turn_1 = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "id": "fc_1",
                "call_id": "call_1",
                "name": "bash",
                "arguments": json!({ "command": probe_cmd }).to_string(),
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 100,
                    "input_tokens_details": { "cached_tokens": 20 },
                    "output_tokens": 15,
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
                "id": "msg_1",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "Done with direct unix proxy." }],
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 120,
                    "input_tokens_details": { "cached_tokens": 40 },
                    "output_tokens": 10,
                }
            }
        })
    );

    let model_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock model server");
    let model_port = model_listener.local_addr().expect("model addr").port();
    let seen_requests = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let seen_bg = Arc::clone(&seen_requests);
    let replies = vec![sse_turn_1, sse_turn_2];
    std::thread::spawn(move || {
        for (stream, sse_body) in model_listener.incoming().flatten().zip(replies) {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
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
                if let Some((name, value)) = trimmed.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = value.trim().parse().unwrap_or(0);
                    } else if name.eq_ignore_ascii_case("authorization") {
                        auth_header = Some(value.trim().to_owned());
                    }
                }
            }
            if content_length > 0 {
                let mut discard = vec![0_u8; content_length];
                let _ = reader.read_exact(&mut discard);
            }
            seen_bg
                .lock()
                .expect("lock seen")
                .push((req_line.trim().to_owned(), auth_header));
            let mut writer = stream;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            let _ = writer.write_all(response.as_bytes());
            let _ = writer.flush();
        }
    });

    let swarm = swarm
        .built_in_agent()
        .with("sandbox", json!("bwrap"))
        .with("allow_host_network", json!(true))
        .with("minutes", json!(1.0))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{model_port}/v1")),
        )
        .with("bash_timeout_seconds", json!(30))
        .with("context_window_tokens", json!(100000));
    swarm.ended("agents_finished");

    assert_eq!(
        read(&swarm.run.join("agents/1/result.md")),
        "Done with direct unix proxy."
    );
    let report: Value = serde_json::from_str(&read(&swarm.work(1, "agent_net_report.json")))
        .expect("agent_net_report.json");
    assert_eq!(report["loopback"], "ok:loopback-ok", "{report}");
    assert_eq!(report["auth_visible"], false, "{report}");
    assert_eq!(
        report["tcp_listeners"],
        json!([]),
        "real agent must not open any TCP listening socket on host loopback: {report}"
    );
    assert_eq!(
        report["tcp_sockets"],
        json!([]),
        "real agent must not hold any TCP socket when using unix proxy_socket: {report}"
    );

    let requests = seen_requests.lock().expect("lock seen");
    assert_eq!(requests.len(), 2, "{requests:?}");
    for (line, auth) in requests.iter() {
        assert_eq!(line, "POST /v1/responses HTTP/1.1");
        assert_eq!(auth.as_deref(), Some("Bearer real-agent-host-token"));
    }
}

#[test]
fn judge_proxy_drops_queued_requests_after_timeout_and_bounds_model_error_and_trailers() {
    let (req0_tx, req0_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = std::sync::Arc::new(std::sync::Mutex::new(release_rx));
    let (port, seen) = spawn_mock_model_server(move |_body, index| {
        if index == 0 {
            let _ = req0_tx.send(());
            let _ = release_rx
                .lock()
                .expect("lock release")
                .recv_timeout(Duration::from_secs(30));
        }
        (
            200,
            "application/json",
            json!({
                "output": [{"type": "message", "content": [{"type": "output_text", "text": "ok"}]}],
                "usage": {"input_tokens": 100, "output_tokens": 10},
            })
            .to_string(),
        )
    });

    let judge_cmd = r#"python3 - <<'PY'
import json, os, socket, sys

sock = os.environ["SMENOS_PROXY_SOCKET"]
mode = open("answer").read().strip()

def send_raw(payload):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(10.0)
    s.connect(sock)
    try:
        s.sendall(payload)
    except OSError:
        pass
    chunks = []
    while True:
        try:
            d = s.recv(4096)
        except OSError:
            break
        if not d:
            break
        chunks.append(d)
    s.close()
    return b"".join(chunks)

if mode == "queue":
    conns = []
    for i in range(5):
        body = json.dumps({"model": "gpt-test", "input": f"q{i}"}).encode()
        req = f"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode() + body
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(sock)
        s.sendall(req)
        conns.append(s)
    conns[0].recv(4096)
    sys.exit(0)

big_model = json.dumps({"model": "\u0080" * 300000, "input": "x"}, ensure_ascii=False).encode()
r_model = send_raw(f"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {len(big_model)}\r\nConnection: close\r\n\r\n".encode() + big_model)
if not r_model.startswith(b"HTTP/1.1 400 ") or len(r_model) >= 4096 or b"\\u0080" in r_model or b"\xc2\x80" in r_model:
    sys.stderr.write(f"bad model response len={len(r_model)} head={r_model[:200]!r}\n")
    sys.exit(2)

trailers = (b"X-Pad: " + b"a" * 900 + b"\r\n") * 32 + b"\r\n"
r_trail = send_raw(b"POST /responses HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n" + trailers)
if not r_trail.startswith(b"HTTP/1.1 431 "):
    sys.stderr.write(f"expected 431 for huge chunked trailers, got {r_trail[:200]!r}\n")
    sys.exit(3)

ok_body = json.dumps({"model": "gpt-test", "input": "sub2"}).encode()
r_ok = send_raw(f"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {len(ok_body)}\r\nConnection: close\r\n\r\n".encode() + ok_body)
if not r_ok.startswith(b"HTTP/1.1 200 "):
    sys.stderr.write(f"expected 200 on rolled-over slot, got {r_ok[:200]!r}\n")
    sys.exit(4)
print(json.dumps({"status": "valid", "score": 2, "feedback": "ok"}))
PY"#;

    let swarm = Swarm::new(&[
        "echo queue > answer\nsubmit answer > /dev/null\nawait judged 1\necho check > answer\nsubmit answer > /dev/null\nawait judged 2\nexit 1",
    ]);
    write_valid_openai_auth(&swarm);
    let swarm = swarm
        .with(
            "judge_model",
            json!({
                "provider": "openai-responses",
                "model": "gpt-test",
                "account": "openai",
                "api_base": format!("http://127.0.0.1:{port}/v1"),
                "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
                "timeout_seconds": 10,
            }),
        )
        .with("judge_budget_dollars", json!(5.0))
        .judge_json(json!({
            "command": judge_cmd,
            "sandbox": "bwrap",
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 1,
            "memory_bytes": 134217728,
        }));

    let child = swarm.spawn();
    req0_rx
        .recv_timeout(STATE_WAIT)
        .expect("first judge request reached upstream");
    wait_for("submission 1 timed out", || {
        swarm.run.join("results/1/1.json").exists()
    });
    let _ = release_tx.send(());
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r1 = swarm.result("1", 1);
    assert!(
        fault_notes(&r1, "judge_timeout").contains("time limit of 1 s"),
        "{r1}"
    );
    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "valid", "{r2}");
    let seen_reqs = seen.lock().expect("lock seen");
    assert_eq!(
        seen_reqs.len(),
        2,
        "queued connections from timed-out invocation must not hit upstream: {seen_reqs:?}"
    );
}

#[test]
fn builtin_proxy_fails_closed_when_usage_persistence_breaks_mid_run() {
    let swarm = Swarm::new(&["exit 1"]);
    let ready_fifo = swarm.root.join("ready.fifo");
    let go_fifo = swarm.root.join("go.fifo");
    for fifo in [&ready_fifo, &go_fifo] {
        assert!(
            Command::new("mkfifo")
                .arg(fifo)
                .status()
                .expect("mkfifo")
                .success()
        );
    }
    let hold_cmd = format!(
        "echo ready > \"{}\" && read _ < \"{}\"",
        ready_fifo.display(),
        go_fifo.display()
    );
    let (port, seen) = spawn_mock_model_server(move |_body, index| match index {
        0 => (
            200,
            "text/event-stream",
            openai_sse_bash_with_usage("c1", &hold_cmd, 100, 0, 10),
        ),
        1 => (
            200,
            "text/event-stream",
            openai_sse_bash_with_usage("c2", "echo turn2", 500_000, 0, 50_000),
        ),
        _ => (
            200,
            "text/event-stream",
            openai_sse_message("bypassed-fail-closed"),
        ),
    });
    write_valid_openai_auth(&swarm);
    let swarm = configure_real_agent(swarm, port).with("budget_dollars", json!(10.0));
    let child = swarm.spawn();

    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let ready_bg = ready_fifo.clone();
    let reader = std::thread::spawn(move || {
        let _ = std::fs::read_to_string(&ready_bg);
        let _ = ready_tx.send(());
    });
    ready_rx
        .recv_timeout(STATE_WAIT)
        .expect("turn 1 bash reached ready fifo");
    assert!(reader.join().is_ok());
    assert!(swarm.run.join("proxy-usage/1.json").is_file());
    std::fs::remove_dir_all(swarm.run.join("proxy-usage")).expect("remove proxy-usage dir");
    std::fs::write(&go_fifo, "go\n").expect("release turn 1");

    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert!(!swarm.run.join("agents/1/result.md").exists());
    let seen_reqs = seen.lock().expect("lock seen");
    assert_eq!(
        seen_reqs.len(),
        2,
        "proxy must fail closed after persistence failure instead of forwarding turn 3"
    );
    let exits = swarm.events_named("agent_exit");
    assert_eq!(exits.len(), 1, "{exits:?}");
    let last_line = exits[0]["output_last_line"]
        .as_str()
        .expect("output_last_line");
    assert!(last_line.contains("persist"), "{last_line}");
    let root_str = swarm.root.display().to_string();
    assert!(
        !last_line.contains(&root_str),
        "host path leaked: {last_line}"
    );
}
