use super::*;

#[test]
fn judge_proxy_multi_endpoint_validation_refuses_bad_names_collisions_and_overlaps() {
    let valid_endpoint = |account: &str| {
        json!({
            "provider": "openrouter",
            "api_base": "https://openrouter.ai/api/v1",
            "account": account,
        })
    };

    let bwrap_judge = json!({
        "command": "echo '{\"valid\":true,\"measure\":1}'",
        "sandbox": "bwrap",
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    });

    let err = Swarm::new(&["exit 1"])
        .judge_json(bwrap_judge.clone())
        .with("judge_proxy", json!({}))
        .refused();
    assert!(
        err.contains(
            "judge_proxy has no endpoints; give at least one named endpoint or omit judge_proxy"
        ),
        "{err}"
    );

    let err = Swarm::new(&["exit 1"])
        .judge_json(bwrap_judge.clone())
        .with("judge_proxy", valid_endpoint("openrouter-a"))
        .refused();
    assert!(
        err.contains("is not a valid run configuration"),
        "legacy flat judge_proxy must be rejected: {err}"
    );

    let too_long = "a".repeat(65);
    for bad_name in ["", "Bad", "../x", "a/b", "-a", "_a", too_long.as_str()] {
        let mut map = serde_json::Map::new();
        map.insert(bad_name.to_owned(), valid_endpoint("openrouter-a"));
        let err = Swarm::new(&["exit 1"])
            .judge_json(bwrap_judge.clone())
            .with("judge_proxy", Value::Object(map))
            .refused();
        assert!(
            err.contains("judge_proxy"),
            "bad endpoint name {bad_name:?} should be refused: {err}"
        );
    }

    let err = Swarm::new(&["exit 1"])
        .judge_json(bwrap_judge.clone())
        .with(
            "judge_proxy",
            json!({
                "a-b": valid_endpoint("openrouter-a"),
                "a_b": valid_endpoint("openrouter-b"),
            }),
        )
        .refused();
    assert!(
        err.contains("a-b") && err.contains("a_b") && err.contains("SMENOS_PROXY_SOCKET_A_B"),
        "expected env-suffix collision error naming both endpoints, got: {err}"
    );

    for (label, second, expected) in [
        (
            "bad-api-base",
            json!({
                "provider": "openrouter",
                "api_base": "ftp://bad.example.com",
                "account": "openrouter-b",
            }),
            "judge_proxy.second.api_base",
        ),
        (
            "auth-base-rejected",
            json!({
                "provider": "openai-responses",
                "api_base": "https://api.openai.com/v1",
                "auth_base": "https://auth.example.com",
            }),
            "unknown field `auth_base`",
        ),
        (
            "auth-file-rejected",
            json!({
                "provider": "openrouter",
                "api_base": "https://openrouter.ai/api/v1",
                "auth_file": "/tmp/auth.json",
            }),
            "unknown field `auth_file`",
        ),
        (
            "bad-account-name",
            json!({
                "provider": "openrouter",
                "api_base": "https://openrouter.ai/api/v1",
                "account": "../escape",
            }),
            "judge_proxy.second",
        ),
        (
            "zero-timeout",
            json!({
                "provider": "openrouter",
                "api_base": "https://openrouter.ai/api/v1",
                "account": "openrouter-b",
                "timeout_seconds": 0,
            }),
            "judge_proxy.second.timeout_seconds",
        ),
        (
            "unknown-field",
            json!({
                "provider": "openrouter",
                "api_base": "https://openrouter.ai/api/v1",
                "account": "openrouter-b",
                "bogus": 1,
            }),
            "unknown field `bogus`",
        ),
    ] {
        let err = Swarm::new(&["exit 1"])
            .judge_json(bwrap_judge.clone())
            .with(
                "judge_proxy",
                json!({
                    "first": valid_endpoint("openrouter-a"),
                    "second": second,
                }),
            )
            .refused();
        assert!(
            err.contains(expected),
            "case {label}: expected {expected:?} in {err}"
        );
    }

    let err = Swarm::new(&["exit 1"])
        .judge_json(json!({
            "command": "echo '{\"valid\":true,\"measure\":1}'",
            "sandbox": "none",
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }))
        .with(
            "judge_proxy",
            json!({
                "first": valid_endpoint("openrouter-a"),
                "second": valid_endpoint("openrouter-b"),
            }),
        )
        .refused();
    assert!(
        err.contains("judge_proxy requires judge sandbox \"bwrap\""),
        "{err}"
    );

    let err = Swarm::new(&["exit 1"])
        .judge_json(json!({
            "verify": {
                "command": "true",
                "sandbox": "none",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            },
            "command": "echo '{\"valid\":true,\"measure\":1}'",
            "sandbox": "bwrap",
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }))
        .with(
            "judge_proxy",
            json!({
                "first": valid_endpoint("openrouter-a"),
                "second": valid_endpoint("openrouter-b"),
            }),
        )
        .refused();
    assert!(err.contains("unknown field `verify`"), "{err}");
}

#[test]
fn judge_proxy_multi_endpoint_routes_providers_recheck_default_and_isolates_sandboxes() {
    let openai_api = MockHttpServer::start("openai-a-server", false);
    let anthropic_api = MockHttpServer::start("haiku-server", false);
    let openrouter_api = MockHttpServer::start("or-1-server", false);

    let future_exp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        + 3600;

    let agent_script = r#"
set -eu
if [ -e /run/smenos-proxy ]; then
  echo "judge proxy dir visible in agent" >&2
  exit 2
fi
python3 - <<'PY'
import os, sys
leaked = [k for k in os.environ if k == "SMENOS_PROXY_SOCKET" or k == "SMENOS_PROXY_SOCKETS" or k.startswith("SMENOS_PROXY_SOCKET_")]
if leaked:
    sys.stderr.write(f"proxy env leaked to agent: {leaked}\n")
    sys.exit(2)
PY
echo 10 > answer; submit answer > /dev/null
await test -e "$PACKAGE/sub1-started"
echo 20 > answer; submit answer > /dev/null
await judged 2
exit 1
"#;

    let swarm = Swarm::new(&[agent_script]);
    let auth_openai = swarm.add_account(
        "judge-openai",
        &json!({
            "access_token": "tok-openai-a",
            "refresh_token": "rt-a",
            "client_id": "cid-a",
            "expires_at": future_exp,
        })
        .to_string(),
    );
    let auth_haiku = swarm.add_account("judge-haiku", r#"{"api_key":"tok-haiku-anthropic"}"#);
    let auth_or = swarm.add_account("judge-or", r#"{"api_key":"tok-or-1-key"}"#);

    std::fs::write(
        swarm.package.join("auth_paths"),
        format!(
            "{}\n{}\n{}\n",
            auth_openai.display(),
            auth_haiku.display(),
            auth_or.display()
        ),
    )
    .expect("write auth_paths");

    let probe_py = r#"
import http.client, json, os, socket, sys

assert "SMENOS_PROXY_SOCKET" not in os.environ, f"unexpected SMENOS_PROXY_SOCKET={os.environ.get('SMENOS_PROXY_SOCKET')!r}"
assert "SMENOS_PROXY_SOCKET_POISON" not in os.environ, "poisoned env leaked"
expected_map = {
    "haiku": "/run/smenos-proxy/haiku.sock",
    "openai_a": "/run/smenos-proxy/openai_a.sock",
    "or-1": "/run/smenos-proxy/or-1.sock",
}
assert os.environ["SMENOS_PROXY_SOCKET_OPENAI_A"] == expected_map["openai_a"]
assert os.environ["SMENOS_PROXY_SOCKET_HAIKU"] == expected_map["haiku"]
assert os.environ["SMENOS_PROXY_SOCKET_OR_1"] == expected_map["or-1"]
raw_sockets = os.environ["SMENOS_PROXY_SOCKETS"]
assert raw_sockets == json.dumps(expected_map, separators=(",", ":"), sort_keys=True), raw_sockets
assert not os.path.exists("/run/smenos-proxy.sock")

for p in open("/package/auth_paths").read().splitlines():
    assert not os.path.exists(p), f"auth file visible inside bwrap: {p}"

for path in expected_map.values():
    try:
        os.chmod(path, 0)
        raise AssertionError(f"socket chmod succeeded: {path}")
    except OSError:
        pass
try:
    open("/run/smenos-proxy/forged.sock", "w").close()
    raise AssertionError("created file in /run/smenos-proxy")
except OSError:
    pass

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, sock_path):
        super().__init__("localhost", timeout=5)
        self._sock_path = sock_path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(self._sock_path)
        self.sock = s

def call(sock_path, path, tag):
    c = UnixHTTP(sock_path)
    body = json.dumps({"tag": tag}).encode()
    c.request("POST", path, body=body, headers={"Content-Type": "application/json", "Authorization": "Bearer spoofed"})
    r = c.getresponse()
    data = r.read()
    c.close()
    return r.status, data

for sock_path, bad_path in [
    (expected_map["openai_a"], "/messages"),
    (expected_map["haiku"], "/responses"),
    (expected_map["or-1"], "/responses"),
]:
    st, _ = call(sock_path, bad_path, "bad")
    assert st == 403, f"expected 403 on {sock_path} {bad_path}, got {st}"

servers = []
for sock_path, good_path, expected_server in [
    (expected_map["openai_a"], "/responses", "openai-a-server"),
    (expected_map["haiku"], "/messages", "haiku-server"),
    (expected_map["or-1"], "/chat/completions", "or-1-server"),
]:
    st, data = call(sock_path, good_path, stage_tag)
    assert st == 200, f"expected 200 on {sock_path} {good_path}, got {st}: {data!r}"
    parsed = json.loads(data.decode())
    assert parsed["server"] == expected_server, parsed
    servers.append(parsed["server"])
"#;

    let judge_cmd = format!(
        r#"
set -eu
orig=$(cat answer)
touch started
if [ "$SMENOS_SUBMISSION" = "1" ]; then
  until [ -e "$PACKAGE/open-1" ]; do sleep 0.02; done
fi
python3 - <<'PY'
import os
stage_tag = "command-" + os.environ["SMENOS_SUBMISSION"]
{probe_py}
print(json.dumps({{"valid": True, "measure": float(open("answer").read().strip()), "notes": "cmd:" + ",".join(servers)}}))
PY
"#
    );

    let recheck_cmd = format!(
        r#"
set -eu
python3 - <<'PY'
import os
stage_tag = "recheck-" + os.environ["SMENOS_SUBMISSION"]
{probe_py}
j = json.load(open(os.environ["SMENOS_JUDGMENT"]))
j["notes"] = "recheck:" + ",".join(servers)
print(json.dumps(j))
PY
"#
    );

    let swarm = swarm
        .with("sandbox", json!("bwrap"))
        .with("judge_concurrency", json!(2))
        .with(
            "judge_proxy",
            json!({
                "openai_a": {
                    "provider": "openai-responses",
                    "api_base": format!("http://127.0.0.1:{}/v1", openai_api.port),
                    "account": "judge-openai",
                },
                "haiku": {
                    "provider": "anthropic",
                    "api_base": format!("http://127.0.0.1:{}/v1", anthropic_api.port),
                    "account": "judge-haiku",
                },
                "or-1": {
                    "provider": "openrouter",
                    "api_base": format!("http://127.0.0.1:{}/api/v1", openrouter_api.port),
                    "account": "judge-or",
                },
            }),
        )
        .judge_json(json!({
            "command": judge_cmd,
            "sandbox": "bwrap",
            "mount_results": true,
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
            "recheck": {
                "command": recheck_cmd,
                "time_limit_seconds": 30,
                "memory_bytes": 134217728,
            },
        }));

    swarm.config_write();
    let child = swarm
        .command("run")
        .env("SMENOS_PROXY_SOCKET", "/tmp/poison-default.sock")
        .env("SMENOS_PROXY_SOCKETS", r#"{"poison":"/tmp/poison.sock"}"#)
        .env("SMENOS_PROXY_SOCKET_POISON", "/tmp/poison.sock")
        .env("SMENOS_PROXY_SOCKET_HAIKU", "/tmp/poison-haiku.sock")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn multi-endpoint run");
    wait_for("sub 1 started in judge", || {
        swarm.run.join("judge/1/work/started").exists()
    });
    std::fs::write(swarm.package.join("sub1-started"), "").expect("mark sub 1 started");
    wait_for("sub 2 buffered for recheck", || {
        swarm.run.join("judge/2").is_dir() && !swarm.run.join("judge/2/work").exists()
    });
    std::fs::write(swarm.package.join("open-1"), "").expect("open sub 1");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert_eq!(
        swarm.result("1", 1)["notes"],
        "cmd:openai-a-server,haiku-server,or-1-server"
    );
    assert_eq!(
        swarm.result("1", 2)["notes"],
        "recheck:openai-a-server,haiku-server,or-1-server"
    );
    assert_eq!(swarm.events_named("recheck").len(), 1);

    let oa_reqs = openai_api.requests();
    assert_eq!(oa_reqs.len(), 3, "{oa_reqs:?}");
    assert!(
        oa_reqs
            .iter()
            .all(|r| r.2.as_deref() == Some("Bearer tok-openai-a")),
        "{oa_reqs:?}"
    );
    let fb_reqs = anthropic_api.raw_requests();
    assert_eq!(fb_reqs.len(), 3, "{fb_reqs:?}");
    assert!(
        fb_reqs.iter().all(|r| {
            r.1.get("x-api-key").map(String::as_str) == Some("tok-haiku-anthropic")
                && !r.1.contains_key("authorization")
        }),
        "{fb_reqs:?}"
    );
    let or_reqs = openrouter_api.requests();
    assert_eq!(or_reqs.len(), 3, "{or_reqs:?}");
    assert!(
        or_reqs
            .iter()
            .all(|r| r.2.as_deref() == Some("Bearer tok-or-1-key")),
        "{or_reqs:?}"
    );
    assert_judge_dir_empty(&swarm);

    let long_name = "e".repeat(64);
    let long_env = format!("SMENOS_PROXY_SOCKET_{}", "E".repeat(64));
    let long_inside = format!("/run/smenos-proxy/{long_name}.sock");
    let with_default_cmd = format!(
        r#"
set -eu
test "$SMENOS_PROXY_SOCKET" = "/run/smenos-proxy/default.sock"
test "$SMENOS_PROXY_SOCKET_DEFAULT" = "/run/smenos-proxy/default.sock"
test "$SMENOS_PROXY_SOCKET_HAIKU" = "/run/smenos-proxy/haiku.sock"
python3 - <<'PY'
import http.client, json, os, socket
expected = {{
    "default": "/run/smenos-proxy/default.sock",
    "{long_name}": "{long_inside}",
    "haiku": "/run/smenos-proxy/haiku.sock",
}}
assert os.environ["{long_env}"] == "{long_inside}"
assert json.loads(os.environ["SMENOS_PROXY_SOCKETS"]) == expected
class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, p):
        super().__init__("localhost", timeout=5)
        self._p = p
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(self._p)
        self.sock = s
for sock_path, api_path, srv in [
    (os.environ["SMENOS_PROXY_SOCKET"], "/chat/completions", "or-1-server"),
    (os.environ["SMENOS_PROXY_SOCKET_HAIKU"], "/messages", "haiku-server"),
    (os.environ["{long_env}"], "/responses", "openai-a-server"),
]:
    c = UnixHTTP(sock_path)
    c.request("POST", api_path, body=b"{{}}", headers={{"Content-Type": "application/json"}})
    r = c.getresponse()
    body = json.loads(r.read().decode())
    c.close()
    assert r.status == 200 and body["server"] == srv, (r.status, body)
print(json.dumps({{"valid": True, "measure": 1, "notes": "default-and-64char-ok"}}))
PY
"#
    );
    let mut proxy_with_default = serde_json::Map::new();
    proxy_with_default.insert(
        "default".to_owned(),
        json!({
            "provider": "openrouter",
            "api_base": format!("http://127.0.0.1:{}/api/v1", openrouter_api.port),
            "account": "judge-or",
        }),
    );
    proxy_with_default.insert(
        "haiku".to_owned(),
        json!({
            "provider": "anthropic",
            "api_base": format!("http://127.0.0.1:{}/v1", anthropic_api.port),
            "account": "judge-haiku",
        }),
    );
    proxy_with_default.insert(
        long_name,
        json!({
            "provider": "openai-responses",
            "api_base": format!("http://127.0.0.1:{}/v1", openai_api.port),
            "account": "judge-openai",
        }),
    );
    let default_swarm = Swarm::new(&["echo 1 > a; submit a > /dev/null; await judged 1; exit 1"]);
    default_swarm.add_account(
        "judge-openai",
        &json!({
            "access_token": "tok-openai-a",
            "refresh_token": "rt-a",
            "client_id": "cid-a",
            "expires_at": future_exp,
        })
        .to_string(),
    );
    default_swarm.add_account("judge-haiku", r#"{"api_key":"tok-haiku-anthropic"}"#);
    default_swarm.add_account("judge-or", r#"{"api_key":"tok-or-1-key"}"#);
    let default_swarm = default_swarm
        .with("sandbox", json!("bwrap"))
        .with("judge_proxy", Value::Object(proxy_with_default))
        .judge_json(json!({
            "command": with_default_cmd,
            "sandbox": "bwrap",
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        }));
    default_swarm.ended("agents_ended");
    assert_eq!(
        default_swarm.result("1", 1)["notes"],
        "default-and-64char-ok"
    );

    let scrub_check = r#"python3 - <<'PY'
import os, sys
leaked = [k for k in os.environ if k == "SMENOS_PROXY_SOCKET" or k == "SMENOS_PROXY_SOCKETS" or k.startswith("SMENOS_PROXY_SOCKET_")]
if leaked:
    sys.stderr.write(f"poisoned proxy env leaked: {leaked}\n")
    sys.exit(2)
PY"#;
    let unsandboxed_swarm = Swarm::new(&[&format!(
        "{scrub_check}\necho 1 > a; submit a > /dev/null; await judged 1; exit 1"
    )])
    .with("sandbox", json!("none"))
    .judge_json(json!({
        "command": format!("{scrub_check}\necho '{{\"valid\":true,\"measure\":1,\"notes\":\"scrubbed\"}}'"),
        "sandbox": "none",
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 15,
        "memory_bytes": 134217728,
    }));
    unsandboxed_swarm.config_write();
    let scrub_out = finished(
        unsandboxed_swarm
            .command("run")
            .env("SMENOS_PROXY_SOCKET", "/tmp/poison.sock")
            .env("SMENOS_PROXY_SOCKETS", r#"{"a":"/tmp/poison.sock"}"#)
            .env("SMENOS_PROXY_SOCKET_POISON", "/tmp/poison.sock")
            .env("SMENOS_PROXY_SOCKET_DEFAULT", "/tmp/poison.sock")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn unsandboxed scrub run"),
    );
    assert!(
        scrub_out.status.success(),
        "{}",
        String::from_utf8_lossy(&scrub_out.stderr)
    );
    assert_eq!(unsandboxed_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(unsandboxed_swarm.result("1", 1)["notes"], "scrubbed");
}

#[test]
fn judge_proxy_multi_endpoint_drain_continue_and_concurrent_refresh_lock() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, atomic::AtomicUsize};

    let refresh_listener = TcpListener::bind("127.0.0.1:0").expect("bind refresh");
    let refresh_port = refresh_listener.local_addr().expect("refresh addr").port();
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let refresh_calls_bg = Arc::clone(&refresh_calls);
    std::thread::spawn(move || {
        for incoming in refresh_listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let count = refresh_calls_bg.fetch_add(1, Ordering::SeqCst) + 1;
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let mut content_length = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = h.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; content_length];
            if content_length > 0 {
                let _ = reader.read_exact(&mut body);
            }
            let payload = json!({
                "access_token": format!("refreshed-shared-token-{count}"),
                "refresh_token": format!("refreshed-rt-{count}"),
                "expires_in": 3600,
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let api_1 = MockHttpServer::start("acct-1-api", false);
    let api_2 = MockHttpServer::start("acct-2-api", false);

    let concurrent_judge = r#"python3 - <<'PY'
import http.client, json, os, socket, threading

s1 = os.environ["SMENOS_PROXY_SOCKET_ACCT_1"]
s2 = os.environ["SMENOS_PROXY_SOCKET_ACCT_2"]
barrier = threading.Barrier(8)
errors = []
servers = []
lock = threading.Lock()

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, p):
        super().__init__("localhost", timeout=10)
        self._p = p
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(10)
        s.connect(self._p)
        self.sock = s

def worker(sock_path, expected):
    try:
        barrier.wait()
        c = UnixHTTP(sock_path)
        c.request("POST", "/responses", body=b"{}", headers={"Content-Type": "application/json"})
        r = c.getresponse()
        body = json.loads(r.read().decode())
        c.close()
        if r.status != 200 or body.get("server") != expected:
            with lock:
                errors.append((sock_path, r.status, body))
        else:
            with lock:
                servers.append(body["server"])
    except Exception as exc:
        with lock:
            errors.append((sock_path, repr(exc)))

threads = []
for i in range(4):
    threads.append(threading.Thread(target=worker, args=(s1, "acct-1-api")))
    threads.append(threading.Thread(target=worker, args=(s2, "acct-2-api")))
for t in threads:
    t.start()
for t in threads:
    t.join()
assert not errors, f"concurrent refresh errors: {errors}"
assert len(servers) == 8, servers
print(json.dumps({"valid": True, "measure": 1, "notes": "concurrent-refresh-ok"}))
PY"#;

    let refresh_swarm = Swarm::new(&["echo 1 > a; submit a > /dev/null; await judged 1; exit 1"]);
    let shared_auth = refresh_swarm.add_account(
        "shared-oauth",
        &json!({
            "access_token": "expired-shared-token",
            "refresh_token": "old-shared-rt",
            "client_id": "cid-shared",
            "expires_at": 1,
            "auth_base": format!("http://127.0.0.1:{refresh_port}"),
        })
        .to_string(),
    );
    let refresh_swarm = refresh_swarm
        .with("sandbox", json!("bwrap"))
        .with(
            "judge_proxy",
            json!({
                "acct_1": {
                    "provider": "openai-responses",
                    "api_base": format!("http://127.0.0.1:{}/v1", api_1.port),
                    "account": "shared-oauth",
                },
                "acct_2": {
                    "provider": "openai-responses",
                    "api_base": format!("http://127.0.0.1:{}/v1", api_2.port),
                    "account": "shared-oauth",
                },
            }),
        )
        .judge_json(json!({
            "command": concurrent_judge,
            "sandbox": "bwrap",
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        }));
    refresh_swarm.ended("agents_ended");
    assert_eq!(
        refresh_swarm.result("1", 1)["notes"],
        "concurrent-refresh-ok"
    );
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    let r1 = api_1.requests();
    let r2 = api_2.requests();
    assert_eq!(r1.len(), 4, "{r1:?}");
    assert_eq!(r2.len(), 4, "{r2:?}");
    assert!(
        r1.iter()
            .chain(r2.iter())
            .all(|req| req.2.as_deref() == Some("Bearer refreshed-shared-token-1")),
        "expected every concurrent request to use the single refreshed token"
    );
    let saved_auth: Value =
        serde_json::from_str(&read(&shared_auth)).expect("read refreshed shared auth");
    assert_eq!(saved_auth["access_token"], "refreshed-shared-token-1");

    let haiku_api = MockHttpServer::start("haiku-dc", false);
    let or_api = MockHttpServer::start("or-dc", false);
    let extra_api = MockHttpServer::start("extra-dc", false);

    let dc_judge = r#"
set -eu
if [ -e /package/judge-limit ]; then
  until [ -e /package/both-submitted ]; do sleep 0.02; done
  echo "judge limit hit" >&2
  exit 3
fi
python3 - <<'PY'
import http.client, json, os, socket
sockets = json.loads(os.environ["SMENOS_PROXY_SOCKETS"])
class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, p):
        super().__init__("localhost", timeout=5)
        self._p = p
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(self._p)
        self.sock = s
hits = []
for name, path in sorted(sockets.items()):
    api_path = "/messages" if name == "haiku" else "/chat/completions"
    c = UnixHTTP(path)
    c.request("POST", api_path, body=b"{}", headers={"Content-Type": "application/json"})
    r = c.getresponse()
    body = json.loads(r.read().decode())
    c.close()
    assert r.status == 200, (name, r.status, body)
    hits.append(f"{name}:{body['server']}")
print(json.dumps({"valid": True, "measure": float(open("answer").read().strip()), "notes": ",".join(hits)}))
PY
"#;

    let dc_swarm = Swarm::new(&[
        r#"
if [ ! -e submitted ]; then
  touch submitted
  echo 5 > answer; submit answer > /dev/null
  touch sub1_done
  idle
fi
await judged 1
exit 1"#,
        r#"
if [ ! -e submitted ]; then
  touch submitted
  await test -e "$PACKAGE/sub1-submitted"
  echo 3 > answer; submit answer > /dev/null
  touch sub2_done
  idle
fi
await judged 1
exit 1"#,
    ])
    .with("sandbox", json!("bwrap"))
    .judge_json(json!({
        "command": dc_judge,
        "sandbox": "bwrap",
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 134217728,
    }));
    dc_swarm.add_account("dc-haiku", r#"{"api_key":"tok-dc-haiku"}"#);
    dc_swarm.add_account("dc-or", r#"{"api_key":"tok-dc-or"}"#);
    dc_swarm.add_account("dc-extra", r#"{"api_key":"tok-dc-extra"}"#);

    let dc_swarm = dc_swarm.with(
        "judge_proxy",
        json!({
            "haiku": {
                "provider": "anthropic",
                "api_base": format!("http://127.0.0.1:{}/v1", haiku_api.port),
                "account": "dc-haiku",
            },
            "or-1": {
                "provider": "openrouter",
                "api_base": format!("http://127.0.0.1:{}/api/v1", or_api.port),
                "account": "dc-or",
            },
        }),
    );

    std::fs::write(dc_swarm.package.join("judge-limit"), "limit\n").expect("set limit");
    let dc_child = dc_swarm.spawn();
    wait_for("sub 1 submitted", || dc_swarm.work(1, "sub1_done").exists());
    std::fs::write(dc_swarm.package.join("sub1-submitted"), "").expect("mark sub1");
    wait_for("sub 2 submitted", || dc_swarm.work(2, "sub2_done").exists());
    std::fs::write(dc_swarm.package.join("both-submitted"), "").expect("mark both");
    let dc_out = finished(dc_child);
    assert!(
        dc_out.status.success(),
        "{}",
        String::from_utf8_lossy(&dc_out.stderr)
    );
    assert_eq!(dc_swarm.end()["reason"], "judge_usage_limit");
    std::fs::remove_file(dc_swarm.package.join("judge-limit")).expect("clear limit");

    let saved_agent_auth = read(
        &dc_swarm
            .root
            .join("smenos-config/accounts/openai/auth.json"),
    );
    std::fs::remove_dir_all(dc_swarm.root.join("smenos-config/accounts/openai"))
        .expect("remove agent auth for drain");

    let drain_out = dc_swarm
        .command("drain")
        .args(["--max-submissions", "1"])
        .stdin(Stdio::null())
        .output()
        .expect("run multi-endpoint drain");
    assert!(
        drain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drain_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain_out.stdout),
        "smenos: the run ended: drain_limit\n"
    );
    assert_eq!(
        dc_swarm.result("1", 1)["notes"],
        "haiku:haiku-dc,or-1:or-dc"
    );
    assert!(!dc_swarm.run.join("results/2/2.json").exists());

    dc_swarm.add_account("openai", &saved_agent_auth);
    let dc_swarm = dc_swarm.with(
        "judge_proxy",
        json!({
            "haiku": {
                "provider": "anthropic",
                "api_base": format!("http://127.0.0.1:{}/v1", haiku_api.port),
                "account": "dc-haiku",
            },
            "extra": {
                "provider": "openrouter",
                "api_base": format!("http://127.0.0.1:{}/api/v1", extra_api.port),
                "account": "dc-extra",
            },
        }),
    );
    dc_swarm.continued("agents_ended");
    assert_eq!(
        dc_swarm.result("2", 2)["notes"],
        "extra:extra-dc,haiku:haiku-dc"
    );
    assert!(
        extra_api
            .requests()
            .iter()
            .all(|r| r.2.as_deref() == Some("Bearer tok-dc-extra"))
    );
}

#[test]
fn judge_proxy_timeout_and_judge_time_limit_overflow_rejected_and_proxy_never_panics() {
    let bwrap_judge = json!({
        "command": "echo '{\"valid\":true,\"measure\":1}'",
        "sandbox": "bwrap",
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    });

    let near_instant_max = {
        let mut lo: u64 = 0;
        let mut hi: u64 = u64::MAX;
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            if Instant::now()
                .checked_add(Duration::from_secs(mid))
                .is_some()
            {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo.saturating_sub(2)
    };

    for (label, timeout_seconds) in [
        ("u64-max", u64::MAX),
        ("i64-max", i64::MAX as u64),
        ("near-instant-max", near_instant_max),
    ] {
        let err = Swarm::new(&["exit 1"])
            .judge_json(bwrap_judge.clone())
            .with(
                "judge_proxy",
                json!({
                    "primary": {
                        "provider": "openrouter",
                        "api_base": "https://openrouter.ai/api/v1",
                        "account": "openrouter",
                        "timeout_seconds": timeout_seconds,
                    }
                }),
            )
            .refused();
        assert!(
            err.contains("judge_proxy.primary.timeout_seconds")
                && err.contains("too large to time")
                && !err.contains("panicked"),
            "case {label}: {err}"
        );
    }

    let huge_minutes_err = Swarm::new(&["exit 1"])
        .with("minutes", json!(2e17))
        .refused();
    assert!(
        huge_minutes_err.contains("minutes")
            && huge_minutes_err.contains("too long to time")
            && !huge_minutes_err.contains("panicked"),
        "{huge_minutes_err}"
    );

    for (label, judge_cfg, expected) in [
        (
            "judge-time-limit-u64-max",
            json!({
                "command": "echo '{\"valid\":true,\"measure\":1}'",
                "sandbox": "bwrap",
                "objective": {"kind": "single-direction", "direction": "lower"},
                "time_limit_seconds": u64::MAX,
                "memory_bytes": 67108864,
            }),
            "time_limit_seconds",
        ),
        (
            "preflight-time-limit-near-instant-max",
            json!({
                "preflight": {
                    "command": "true",
                    "time_limit_seconds": near_instant_max,
                    "memory_bytes": 67108864,
                },
                "command": "echo '{\"valid\":true,\"measure\":1}'",
                "sandbox": "bwrap",
                "objective": {"kind": "single-direction", "direction": "lower"},
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            }),
            "preflight.time_limit_seconds",
        ),
        (
            "recheck-time-limit-u64-max",
            json!({
                "recheck": {
                    "command": "cat \"$SMENOS_JUDGMENT\"",
                    "time_limit_seconds": u64::MAX,
                    "memory_bytes": 67108864,
                },
                "command": "echo '{\"valid\":true,\"measure\":1}'",
                "sandbox": "bwrap",
                "objective": {"kind": "single-direction", "direction": "lower"},
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            }),
            "recheck.time_limit_seconds",
        ),
    ] {
        let err = Swarm::new(&["exit 1"]).judge_json(judge_cfg).refused();
        assert!(
            err.contains(expected)
                && err.contains("too large to time")
                && !err.contains("panicked"),
            "case {label}: {err}"
        );
    }

    let upstream = MockHttpServer::start("overflow-ok", true);
    let agent_script = r#"
python3 - <<'PY'
import socket

def send_req(payload):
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

fixed = send_req(
    b"POST /chat/completions HTTP/1.1\r\n"
    b"Host: 127.0.0.1\r\n"
    b"Content-Type: application/json\r\n"
    b"Content-Length: 13\r\n\r\n"
    b'{"ok":"body"}'
)
chunked = send_req(
    b"POST /chat/completions HTTP/1.1\r\n"
    b"Host: 127.0.0.1\r\n"
    b"Content-Type: application/json\r\n"
    b"Transfer-Encoding: chunked\r\n\r\n"
    b'd\r\n{"ok":"body"}\r\n0\r\n\r\n'
)
with open("fixed_resp", "w") as f:
    f.write(fixed)
with open("chunked_resp", "w") as f:
    f.write(chunked)
PY
exit 1
"#;
    let swarm = Swarm::new(&[agent_script]);
    swarm.add_account("openrouter", r#"{"api_key":"sk-overflow-test"}"#);
    let swarm = swarm
        .with("sandbox", json!("bwrap"))
        .with("provider", json!("openrouter"))
        .with(
            "api_base",
            json!(format!("http://127.0.0.1:{}/v1", upstream.port)),
        )
        .with("account", json!("openrouter"));
    let out = swarm.finish();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("panicked"),
        "proxy panicked: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert!(
        read(&swarm.work(1, "fixed_resp")).contains("200 OK"),
        "{}",
        read(&swarm.work(1, "fixed_resp"))
    );
    assert!(
        read(&swarm.work(1, "chunked_resp")).contains("200 OK"),
        "{}",
        read(&swarm.work(1, "chunked_resp"))
    );
}
