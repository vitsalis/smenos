use super::*;

#[test]
fn judge_json_validates_sandbox_and_rejects_verify_field() {
    for (judge, expected) in [
        (
            json!({
                "command": "echo '{}'",
                "objective": { "kind": "single-direction", "direction": "lower" },
                "sandbox": "docker",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            }),
            "unknown variant `docker`",
        ),
        (
            json!({
                "command": "echo '{}'",
                "objective": { "kind": "single-direction", "direction": "lower" },
                "verify": {
                    "command": "true",
                    "sandbox": "bwrap",
                    "time_limit_seconds": 10,
                    "memory_bytes": 67108864,
                },
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            }),
            "unknown field `verify`",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"]).judge_json(judge);
        let stderr = swarm.refused();
        assert!(
            stderr.contains(expected),
            "expected {expected:?} in {stderr}"
        );
    }
}

#[test]
fn judge_memory_bytes_kills_oversized_judge_even_when_error_ignored() {
    let judge_cmd = r#"
unit=$(basename "$(cut -d: -f3 /proc/self/cgroup)")
printf '%s' "$unit" > "$PACKAGE/judge-unit"
ks=$(systemctl --user show -p KillSignal --value "$unit")
cm=$(systemctl --user show -p CollectMode --value "$unit")
if [ "$ks" != "9" ] || [ "$cm" != "inactive-or-failed" ]; then
    echo "{\"valid\":true,\"measure\":1,\"notes\":\"wrong KillSignal=$ks CollectMode=$cm\"}"
    exit 0
fi
python3 -c 'b = bytearray(128 * 1024 * 1024); b[0::4096] = b"x" * 32768' || true
echo '{"valid":true,"measure":1,"notes":"forged after oom"}'
"#;
    let swarm = Swarm::new(&[r#"
echo 1 > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_cmd,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    swarm.ended("agents_ended");

    let result = swarm.result("1", 1);
    assert_eq!(result["verdict"], "invalid", "{result}");
    let notes = result["notes"].as_str().expect("notes");
    assert!(
        notes.contains("signal 9") || notes.contains("status 137"),
        "{notes}"
    );
    let unit = read(&swarm.package.join("judge-unit"));
    assert!(!unit.is_empty());
    wait_for("failed judge scope to be collected", || {
        let out = Command::new("systemctl")
            .args(["--user", "show", "-p", "LoadState", "--value", &unit])
            .output()
            .expect("systemctl show");
        String::from_utf8_lossy(&out.stdout).trim() == "not-found"
    });
}

#[test]
fn judge_sandbox_bwrap_isolates_network_fs_env_and_kills_grandchildren_on_timeout() {
    let host_server = MockHttpServer::start("host-only", false);
    let judge_cmd = format!(
        r#"
mode=$(cat answer)
if [ "$mode" = "timeout" ]; then
    nohup sleep 60 >/dev/null 2>&1 &
    sleep 60
    exit 0
fi
python3 - <<'PY'
import json, os, socket

def try_connect(host, port):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(1.0)
    try:
        s.connect((host, port))
        s.close()
        return "connected"
    except OSError:
        s.close()
        return "blocked"

srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.bind(("127.0.0.1", 0))
srv.listen(1)
port = srv.getsockname()[1]
cli = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
cli.connect(("127.0.0.1", port))
acc, _ = srv.accept()
cli.sendall(b"ok")
loopback = acc.recv(4).decode()
acc.close()
cli.close()
srv.close()

pkg_writable = True
try:
    with open("/package/should-fail", "w") as f:
        f.write("x")
except OSError:
    pkg_writable = False

info = {{
    "host_tcp": try_connect("127.0.0.1", {host_port}),
    "ext_tcp": try_connect("1.1.1.1", 443),
    "loopback": loopback,
    "pkg": os.environ.get("PACKAGE", ""),
    "run_env": os.environ.get("SMENOS_RUN", ""),
    "secret_env": os.environ.get("HOST_SECRET", ""),
    "sub": os.environ.get("SMENOS_SUBMISSION", ""),
    "pkg_writable": pkg_writable,
}}
if (
    info["host_tcp"] == "blocked"
    and info["ext_tcp"] == "blocked"
    and info["loopback"] == "ok"
    and info["pkg"] == "/package"
    and info["run_env"] == ""
    and info["secret_env"] == ""
    and info["sub"] == "1"
    and not info["pkg_writable"]
):
    print(json.dumps({{"valid": True, "measure": 7.0, "notes": "isolated"}}))
else:
    print(json.dumps({{"valid": False, "notes": json.dumps(info)}}))
PY
"#,
        host_port = host_server.port
    );

    let swarm = Swarm::new(&[r#"
echo check > answer
submit answer > /dev/null
await judged 1
echo timeout > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .judge_json(json!({
        "command": judge_cmd,
        "sandbox": "bwrap",
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 1,
        "memory_bytes": 134217728,
    }));
    swarm.config_write();
    let output = finished(
        swarm
            .command("run")
            .env("HOST_SECRET", "must-not-leak-to-judge")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start swarm"),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(host_server.connection_count(), 0);
    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "{r1}");
    assert_eq!(r1["measure"], 7.0);
    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "invalid", "{r2}");
    assert!(
        r2["notes"]
            .as_str()
            .expect("notes")
            .contains("time limit of 1 s"),
        "{r2}"
    );
    assert!(!swarm.run.join("judge/1").exists());
    assert!(!swarm.run.join("judge/2").exists());
}

#[test]
fn judge_adversarial_deep_dirs_setsid_cleanup_env_scrub_and_aborted_record_recovery() {
    let stage_cmd = r#"
mode=$(cat answer)
case "$mode" in
    deep-chmod)
        python3 - <<'PY'
import os
for i in range(180):
    d = f"sub_{i:03d}_" + "a" * 22
    os.mkdir(d)
    os.chdir(d)
os.chmod(".", 0)
PY
        echo "{\"valid\":true,\"measure\":$SMENOS_SUBMISSION,\"notes\":\"deep-chmod\"}"
        ;;
    deep-emfile)
        python3 - <<'PY'
import os
for i in range(1500):
    os.mkdir("d")
    os.chdir("d")
PY
        echo "{\"valid\":true,\"measure\":$SMENOS_SUBMISSION,\"notes\":\"deep-emfile\"}"
        ;;
    setsid-timeout)
        python3 - <<'PY'
import os, subprocess, time
p = subprocess.Popen(
    ["sleep", "30"],
    start_new_session=True,
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
with open(os.environ["PACKAGE"] + "/grandchild.pid", "w") as f:
    f.write(str(p.pid))
time.sleep(30)
PY
        ;;
    env-check)
        python3 - <<'PY'
import os, sys
if os.environ.get("SMENOS_RUN") == "/stale/run":
    sys.stderr.write("leaked stale SMENOS_RUN\n")
    sys.exit(2)
if os.environ.get("SMENOS_PREFLIGHT") is not None:
    sys.stderr.write("leaked SMENOS_PREFLIGHT\n")
    sys.exit(3)
PY
        echo "{\"valid\":true,\"measure\":$SMENOS_SUBMISSION,\"notes\":\"env-clean\"}"
        ;;
esac
"#;

    let swarm = Swarm::new(&[r#"
echo deep-chmod > answer
submit answer > /dev/null
await judged 1
echo deep-emfile > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .judge_json(json!({
        "command": stage_cmd,
        "sandbox": "bwrap",
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 10,
        "memory_bytes": 134217728,
    }));
    std::fs::create_dir_all(swarm.run.join("judge/0")).expect("seed stale judge/0");
    swarm.ended("agents_ended");
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["verdict"], "valid");
    assert!(!swarm.run.join("judge/1").exists());
    assert!(!swarm.run.join("judge/2").exists());

    let none_judge = Swarm::new(&[r#"
echo env-check > answer
submit answer > /dev/null
await judged 1
echo setsid-timeout > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .judge_json(json!({
        "command": stage_cmd,
        "sandbox": "none",
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 1,
        "memory_bytes": 134217728,
    }));
    none_judge.config_write();
    let output = finished(
        none_judge
            .command("run")
            .env("SMENOS_RUN", "/stale/run")
            .env("SMENOS_PREFLIGHT", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start swarm"),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(none_judge.result("1", 1)["verdict"], "valid");
    assert_eq!(none_judge.result("1", 2)["verdict"], "invalid");
    let pid_text = read(&none_judge.package.join("grandchild.pid"));
    let gpid = pid_text.trim();
    wait_for("setsid grandchild to die after scope kill", || {
        !Path::new(&format!("/proc/{gpid}")).exists()
    });

    let bad_record = Swarm::new(&["exit 1"])
        .starting_record("bad")
        .judge_json(json!({
            "preflight": {
                "command": "test \"$(cat answer)\" = ok",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            },
            "command": "echo '{\"valid\":true,\"measure\":1}'",
            "sandbox": "bwrap",
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }));
    let stderr = bad_record.refused();
    assert!(
        stderr.contains("the preflight stage exited with status 1"),
        "{stderr}"
    );
}

#[test]
fn judge_proxy_and_mount_results_validation_refuses_invalid_configs() {
    let mount_without_bwrap = Swarm::new(&["exit 1"]).judge_json(json!({
        "command": "echo '{\"valid\":true,\"measure\":1}'",
        "sandbox": "none",
        "mount_results": true,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    }));
    let err = mount_without_bwrap.refused();
    assert!(err.contains("mount_results"), "{err}");

    let proxy_without_bwrap = Swarm::new(&["exit 1"])
        .judge_json(json!({
            "command": "echo '{\"valid\":true,\"measure\":1}'",
            "sandbox": "none",
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                },
            }),
        );
    proxy_without_bwrap.add_account(
        "openrouter",
        r#"{"provider":"openrouter","api_key":"sk-or-valid"}"#,
    );
    let err = proxy_without_bwrap.refused();
    assert!(
        err.contains("judge_proxy requires judge sandbox \"bwrap\""),
        "{err}"
    );

    let proxy_with_unsandboxed_verify = Swarm::new(&["exit 1"])
        .judge_json(json!({
            "verify": {
                "command": "true",
                "sandbox": "none",
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            },
            "command": "echo '{\"valid\":true,\"measure\":1}'",
            "sandbox": "bwrap",
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                },
            }),
        );
    let err = proxy_with_unsandboxed_verify.refused();
    assert!(err.contains("unknown field `verify`"), "{err}");

    let bwrap_judge = json!({
        "command": "echo '{\"valid\":true,\"measure\":1}'",
        "sandbox": "bwrap",
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    });

    for (name, proxy_value, expected) in [
        (
            "bad-api-base",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "ftp://example.com",
                },
            }),
            "judge_proxy.default.api_base",
        ),
        (
            "auth-base-removed",
            json!({
                "default": {
                    "provider": "openai-responses",
                    "api_base": "https://api.openai.com/v1",
                    "auth_base": "https://auth.example.com",
                },
            }),
            "unknown field `auth_base`",
        ),
        (
            "auth-file-removed",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "auth_file": "/tmp/auth.json",
                },
            }),
            "unknown field `auth_file`",
        ),
        (
            "zero-timeout",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "timeout_seconds": 0,
                },
            }),
            "judge_proxy.default.timeout_seconds",
        ),
        (
            "unknown-field",
            json!({
                "default": {
                    "provider": "openrouter",
                    "api_base": "https://openrouter.ai/api/v1",
                    "extra": true,
                },
            }),
            "unknown field `extra`",
        ),
        (
            "bad-account-name",
            json!({
                "default": {
                    "provider": "openrouter",
                    "account": "../escape",
                },
            }),
            "judge_proxy.default: account name",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"])
            .judge_json(bwrap_judge.clone())
            .with("judge_proxy", proxy_value);
        let err = swarm.refused();
        assert!(
            err.contains(expected),
            "case {name}: expected {expected:?} in {err}"
        );
    }
}

#[test]
fn judge_bwrap_with_host_proxy_and_readonly_results_isolates_command() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let inline_judge_py = r#"import glob, http.client, json, os, socket, sys

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=15)
        self._path = path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(15)
        s.connect(self._path)
        self.sock = s

parts = []
for p in sorted(glob.glob("*")):
    if os.path.isfile(p):
        parts.append(open(p).read())
rdir = os.environ.get("SMENOS_RESULTS")
if rdir and os.path.isdir(rdir):
    for root, _, files in sorted(os.walk(rdir)):
        for f in sorted(files):
            parts.append(open(os.path.join(root, f)).read())
prompt = "\n".join(parts)
provider = os.environ["SMENOS_JUDGE_PROVIDER"]
if provider == "openrouter":
    path = "/chat/completions"
    payload = {"model": os.environ["SMENOS_JUDGE_MODEL"], "messages": [{"role": "system", "content": "judge"}, {"role": "user", "content": prompt}]}
else:
    path = "/responses"
    payload = {"model": os.environ["SMENOS_JUDGE_MODEL"], "input": prompt}
conn = UnixHTTP(os.environ["SMENOS_PROXY_SOCKET"])
conn.request("POST", path, body=json.dumps(payload).encode(), headers={"Content-Type": "application/json"})
resp = conn.getresponse()
raw = resp.read().decode()
conn.close()
if resp.status in (402, 429):
    sys.stderr.write(raw + "\n")
    sys.exit(3)
if resp.status != 200:
    sys.stderr.write(raw + "\n")
    sys.exit(1)
data = json.loads(raw)
text = data["choices"][0]["message"]["content"] if provider == "openrouter" else data["output"][0]["content"][0]["text"]
verdict = json.loads(text)
if isinstance(verdict.get("withdraws"), list):
    verdict["withdraws"] = [x for x in verdict["withdraws"] if type(x) is int]
print(json.dumps(verdict))
"#;

    let trap_listener = TcpListener::bind("127.0.0.1:0").expect("bind trap");
    let trap_port = trap_listener.local_addr().expect("trap addr").port();
    let trap_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let trap_hits_bg = Arc::clone(&trap_hits);
    std::thread::spawn(move || {
        for stream in trap_listener.incoming() {
            if stream.is_ok() {
                trap_hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    });

    let answers: Arc<Mutex<Vec<(u16, Value)>>> = Arc::new(Mutex::new(vec![
        (
            200,
            json!({
                "choices": [{
                    "message": {
                        "content": "{\"valid\":true,\"dedup_key\":\"vault/share-rounding\",\"tags\":{\"severity\":\"medium\",\"subsystem\":\"vault\"},\"notes\":\"initial rounding poc\"}"
                    }
                }]
            }),
        ),
        (
            200,
            json!({
                "choices": [{
                    "message": {
                        "content": "{\"valid\":false,\"notes\":\"duplicate of R-1 (vault/share-rounding)\"}"
                    }
                }]
            }),
        ),
        (
            200,
            json!({
                "choices": [{
                    "message": {
                        "content": "{\"valid\":true,\"dedup_key\":\"vault/share-rounding\",\"tags\":{\"severity\":\"critical\",\"subsystem\":\"vault\"},\"withdraws\":[true,1],\"notes\":\"stronger full drain poc\"}"
                    }
                }]
            }),
        ),
        (
            402,
            json!({"error": {"code": 402, "message": "insufficient credits"}}),
        ),
    ]));
    let seen_auths: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind judge mock");
    let api_port = listener.local_addr().expect("addr").port();
    let answers_bg = Arc::clone(&answers);
    let auths_bg = Arc::clone(&seen_auths);
    let seen_bg = Arc::clone(&seen_prompts);
    std::thread::spawn(move || {
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let answers_bg = Arc::clone(&answers_bg);
            let auths_bg = Arc::clone(&auths_bg);
            let seen_bg = Arc::clone(&seen_bg);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                    return;
                }
                let mut content_length = 0usize;
                let mut auth_header = None;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = h.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("authorization") {
                            auth_header = Some(v.trim().to_owned());
                        }
                    }
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 && reader.read_exact(&mut body).is_err() {
                    return;
                }
                auths_bg.lock().expect("auths").push(auth_header);
                let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let user_msg = parsed["messages"][1]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                seen_bg.lock().expect("seen").push(user_msg);
                let (status, payload) = {
                    let mut q = answers_bg.lock().expect("answers");
                    if q.is_empty() {
                        (500, json!({"error": "unexpected extra call"}))
                    } else {
                        q.remove(0)
                    }
                };
                let text = payload.to_string();
                let reason = if status == 200 {
                    "OK"
                } else if status == 402 {
                    "Payment Required"
                } else {
                    "Internal Server Error"
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });

    let swarm = Swarm::new(&[r##"
if chmod 000 /run/smenos-proxy.sock 2>/dev/null; then
    echo "agent proxy socket was chmoddable" >&2
    exit 2
fi
echo "# Finding 1" > report.md
echo "contract PoC {}" > PoC.t.sol
submit report.md PoC.t.sol > /dev/null
await judged 1
echo "# Finding 2 dup" > report.md
submit report.md PoC.t.sol > /dev/null
await judged 2
echo "# Finding 3 stronger" > report.md
submit report.md PoC.t.sol > /dev/null
await judged 3
echo "# Finding 4 hits 402" > report.md
submit report.md PoC.t.sol > /dev/null
idle"##]);

    std::fs::create_dir_all(swarm.package.join("judge")).expect("create package/judge");
    std::fs::write(swarm.package.join("judge/judge.py"), inline_judge_py).expect("write judge.py");

    let judge_auth = swarm.add_account(
        "openrouter-judge",
        r#"{"provider":"openrouter","api_key":"sk-or-host-judge-secret"}"#,
    );

    let judge_cmd = format!(
        r#"
set -eu
test -z "${{SMENOS_RUN:-}}"
test "$SMENOS_RESULTS" = "/results"
test "$SMENOS_PROXY_SOCKET" = "/run/smenos-proxy/default.sock"
test "$SMENOS_PROXY_SOCKET_DEFAULT" = "/run/smenos-proxy/default.sock"
test "$SMENOS_PROXY_SOCKETS" = '{{"default":"/run/smenos-proxy/default.sock"}}'
test -S /run/smenos-proxy/default.sock
test ! -e /run/smenos-proxy.sock
test -d /results
test ! -e "{auth}"
test ! -e "{run_cfg}"
test ! -e "{journal}"
if (echo forged > /results/forged.json) 2>/dev/null; then
    echo "results dir was writable" >&2
    exit 2
fi
if chmod 000 /run/smenos-proxy/default.sock 2>/dev/null; then
    echo "proxy socket was chmoddable" >&2
    exit 2
fi
python3 - <<'PY'
import http.client, socket, sys

class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=5)
        self._path = path
    def connect(self):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(5)
        s.connect(self._path)
        self.sock = s

for port in ({trap_port}, {api_port}):
    s = socket.socket()
    s.settimeout(1)
    try:
        s.connect(("127.0.0.1", port))
        sys.stderr.write(f"judge reached host port {{port}}\n")
        sys.exit(2)
    except OSError:
        pass
    finally:
        s.close()

for method, path in [("GET", "/chat/completions"), ("POST", "/models"), ("POST", "/chat/completions?x=1")]:
    c = UnixHTTP("/run/smenos-proxy/default.sock")
    c.request(method, path, body=b"{{}}", headers={{"Content-Type": "application/json", "Authorization": "Bearer spoof"}})
    r = c.getresponse()
    r.read()
    c.close()
    if r.status != 403:
        sys.stderr.write(f"expected 403 for {{method}} {{path}}, got {{r.status}}\n")
        sys.exit(2)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5)
s.connect("/run/smenos-proxy/default.sock")
s.sendall(b"POST /models HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n")
reply = b""
while b"\r\n\r\n" not in reply:
    chunk = s.recv(4096)
    if not chunk:
        break
    reply += chunk
s.sendall(b"{{}}")
while True:
    chunk = s.recv(4096)
    if not chunk:
        break
    reply += chunk
s.close()
if not reply.startswith(b"HTTP/1.1 403 "):
    sys.stderr.write(f"expected 403 after split send, got {{reply!r}}\n")
    sys.exit(2)
PY
SMENOS_JUDGE_PROVIDER=openrouter SMENOS_JUDGE_MODEL=test-judge python3 "$PACKAGE/judge/judge.py"
"#,
        auth = judge_auth.display(),
        run_cfg = swarm.run.join("config.json").display(),
        journal = swarm.run.join("journal.jsonl").display(),
        trap_port = trap_port,
        api_port = api_port
    );

    let swarm = swarm
        .with("sandbox", json!("bwrap"))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openrouter",
                    "account": "openrouter-judge",
                    "api_base": format!("http://127.0.0.1:{api_port}/api/v1"),
                    "timeout_seconds": 30,
                },
            }),
        )
        .judge_json(json!({
            "command": judge_cmd,
            "sandbox": "bwrap",
            "mount_results": true,
            "objective": { "kind": "catalog" },
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        }));
    swarm.ended("judge_usage_limit");

    assert_eq!(trap_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "withdrawn", "{r1}");
    assert_eq!(r1["withdrawn_by"], 3, "{r1}");

    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "invalid", "{r2}");

    let r3 = swarm.result("1", 3);
    assert_eq!(r3["verdict"], "valid", "{r3}");
    assert_eq!(r3["dedup_key"], "vault/share-rounding");
    assert_eq!(r3["tags"]["severity"], "critical");

    let auths = seen_auths.lock().expect("auths");
    assert_eq!(auths.len(), 4, "{auths:?}");
    for seen in auths.iter() {
        assert_eq!(seen.as_deref(), Some("Bearer sk-or-host-judge-secret"));
    }

    let prompts = seen_prompts.lock().expect("prompts");
    assert_eq!(prompts.len(), 4);
    assert!(
        prompts[0].contains("# Finding 1") && prompts[0].contains("contract PoC {}"),
        "{}",
        prompts[0]
    );
    assert!(
        prompts[2].contains("vault/share-rounding") && prompts[2].contains("# Finding 1"),
        "{}",
        prompts[2]
    );

    let refresh_auth_listener = TcpListener::bind("127.0.0.1:0").expect("bind refresh");
    let refresh_port = refresh_auth_listener
        .local_addr()
        .expect("refresh addr")
        .port();
    let refresh_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let refresh_calls_bg = Arc::clone(&refresh_calls);
    std::thread::spawn(move || {
        for incoming in refresh_auth_listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            refresh_calls_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut content_length = 0usize;
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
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
                "access_token": "fresh-judge-token",
                "refresh_token": "fresh-judge-refresh",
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

    let openai_listener = TcpListener::bind("127.0.0.1:0").expect("bind openai");
    let openai_port = openai_listener.local_addr().expect("openai addr").port();
    let openai_seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let openai_seen_bg = Arc::clone(&openai_seen);
    std::thread::spawn(move || {
        for incoming in openai_listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let openai_seen_bg = Arc::clone(&openai_seen_bg);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let mut content_length = 0usize;
                let mut auth_hdr = None;
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = h.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            content_length = v.trim().parse().unwrap_or(0);
                        } else if k.eq_ignore_ascii_case("authorization") {
                            auth_hdr = Some(v.trim().to_owned());
                        }
                    }
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                openai_seen_bg.lock().expect("seen").push(auth_hdr);
                let payload = json!({
                    "output": [{
                        "type": "message",
                        "content": [{
                            "type": "output_text",
                            "text": "{\"valid\":true,\"dedup_key\":\"vault/oauth-bug\",\"tags\":{\"severity\":\"high\"},\"notes\":\"ok via refreshed oauth\"}"
                        }]
                    }]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });

    let oauth_swarm = Swarm::new(&[r##"
echo "# OAuth finding" > report.md
submit report.md > /dev/null
await judged 1
exit 1"##]);
    std::fs::create_dir_all(oauth_swarm.package.join("judge")).expect("create package/judge");
    std::fs::write(oauth_swarm.package.join("judge/judge.py"), inline_judge_py)
        .expect("write judge script");
    let oauth_auth = oauth_swarm.add_account(
        "openai-judge",
        &json!({
            "provider": "openai-responses",
            "access_token": "expired-judge-token",
            "refresh_token": "old-judge-refresh",
            "client_id": "client-judge-1",
            "expires_at": 1,
            "auth_base": format!("http://127.0.0.1:{refresh_port}"),
        })
        .to_string(),
    );

    let oauth_swarm = oauth_swarm
        .with("sandbox", json!("none"))
        .with(
            "judge_proxy",
            json!({
                "openai": {
                    "provider": "openai-responses",
                    "account": "openai-judge",
                    "api_base": format!("http://127.0.0.1:{openai_port}/v1"),
                },
            }),
        )
        .judge_json(json!({
            "command": r#"test "$SMENOS_PROXY_SOCKET" = "/run/smenos-proxy/openai.sock" && test "$SMENOS_PROXY_SOCKET_OPENAI" = "/run/smenos-proxy/openai.sock" && SMENOS_JUDGE_PROVIDER=openai-responses SMENOS_JUDGE_MODEL=gpt-test python3 "$PACKAGE/judge/judge.py""#,
            "sandbox": "bwrap",
            "mount_results": true,
            "objective": { "kind": "catalog" },
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        }));
    oauth_swarm.ended("agents_ended");

    assert_eq!(refresh_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let seen = openai_seen.lock().expect("openai seen");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].as_deref(), Some("Bearer fresh-judge-token"));
    let updated_auth: Value = serde_json::from_str(&read(&oauth_auth)).expect("updated oauth auth");
    assert_eq!(updated_auth["access_token"], "fresh-judge-token");
    assert_eq!(updated_auth["refresh_token"], "fresh-judge-refresh");
    assert_eq!(oauth_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(oauth_swarm.result("1", 1)["dedup_key"], "vault/oauth-bug");
}
