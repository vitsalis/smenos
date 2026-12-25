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
    let notes = fault_notes(&result, "judge_error");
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
    and info["sub"] == "/submission"
    and not info["pkg_writable"]
):
    print(json.dumps({{"status": "valid", "score": 7.0, "feedback": "isolated"}}))
else:
    print(json.dumps({{"status": "invalid", "feedback": json.dumps(info)}}))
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
    assert!(
        fault_notes(&r2, "judge_timeout").contains("time limit of 1 s"),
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
        echo '{"status":"valid","score":1,"feedback":"deep-chmod"}'
        ;;
    deep-emfile)
        python3 - <<'PY'
import os
for i in range(1500):
    os.mkdir("d")
    os.chdir("d")
PY
        echo '{"status":"valid","score":2,"feedback":"deep-emfile"}'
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
        echo '{"status":"valid","score":1,"feedback":"env-clean"}'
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
    assert_eq!(none_judge.result("1", 2)["verdict"], "judge_fault");
    let pid_text = read(&none_judge.package.join("grandchild.pid"));
    let gpid = pid_text.trim();
    wait_for("setsid grandchild to die after scope kill", || {
        !Path::new(&format!("/proc/{gpid}")).exists()
    });

    let bad_record = Swarm::new(&["exit 1"])
        .starting_record("bad")
        .judge_json(json!({
            "command": "test \"$(cat answer)\" = ok && echo '{\"status\":\"valid\",\"score\":1}'",
            "sandbox": "bwrap",
            "objective": { "kind": "single-direction", "direction": "lower" },
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        }));
    let stderr = bad_record.refused();
    assert!(
        stderr.contains("the judge faulted on the package's baseline"),
        "{stderr}"
    );
}

#[test]
fn judge_proxy_and_mount_results_validation_refuses_invalid_configs() {
    let mount_removed = Swarm::new(&["exit 1"]).judge_json(json!({
        "command": "echo '{\"status\":\"valid\",\"score\":1}'",
        "sandbox": "bwrap",
        "mount_results": true,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    }));
    let err = mount_removed.refused();
    assert!(err.contains("unknown field `mount_results`"), "{err}");

    let verify_removed = Swarm::new(&["exit 1"]).judge_json(json!({
        "verify": {
            "command": "true",
            "sandbox": "none",
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        },
        "command": "echo '{\"status\":\"valid\",\"score\":1}'",
        "sandbox": "bwrap",
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    }));
    let err = verify_removed.refused();
    assert!(err.contains("unknown field `verify`"), "{err}");

    let legacy_judge_proxy = Swarm::new(&["exit 1"]).with(
        "judge_proxy",
        json!({ "default": { "provider": "openrouter" } }),
    );
    let err = legacy_judge_proxy.refused();
    assert!(err.contains("unknown field `judge_proxy`"), "{err}");

    let model_without_budget = Swarm::new(&["exit 1"]).with("judge_model", json!("gpt-5"));
    let err = model_without_budget.refused();
    assert!(err.contains("judge_budget_dollars"), "{err}");

    let budget_without_model = Swarm::new(&["exit 1"]).with("judge_budget_dollars", json!(5.0));
    let err = budget_without_model.refused();
    assert!(err.contains("judge_model"), "{err}");

    let bwrap_judge = json!({
        "command": "echo '{\"status\":\"valid\",\"score\":1}'",
        "sandbox": "bwrap",
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
    });

    for (name, judge_model_val, expected) in [
        (
            "bad-api-base",
            json!({
                "provider": "openrouter",
                "model": "openai/gpt-5",
                "api_base": "ftp://example.com",
            }),
            "judge_model.api_base",
        ),
        (
            "auth-base-removed",
            json!({
                "provider": "openai-responses",
                "model": "gpt-5",
                "api_base": "https://api.openai.com/v1",
                "auth_base": "https://auth.example.com",
            }),
            "unknown field `auth_base`",
        ),
        (
            "auth-file-removed",
            json!({
                "provider": "openrouter",
                "model": "openai/gpt-5",
                "api_base": "https://openrouter.ai/api/v1",
                "auth_file": "/tmp/auth.json",
            }),
            "unknown field `auth_file`",
        ),
        (
            "zero-timeout",
            json!({
                "provider": "openrouter",
                "model": "openai/gpt-5",
                "api_base": "https://openrouter.ai/api/v1",
                "timeout_seconds": 0,
            }),
            "judge_model.timeout_seconds",
        ),
        (
            "unknown-field",
            json!({
                "provider": "openrouter",
                "model": "openai/gpt-5",
                "api_base": "https://openrouter.ai/api/v1",
                "extra": true,
            }),
            "unknown field `extra`",
        ),
        (
            "bad-account-name",
            json!({
                "provider": "openrouter",
                "model": "openai/gpt-5",
                "account": "../escape",
            }),
            "judge_model: account name",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"])
            .judge_json(bwrap_judge.clone())
            .with("judge_model", judge_model_val)
            .with("judge_budget_dollars", json!(5.0));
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
bdir = os.environ.get("SMENOS_BATON")
if bdir and os.path.isdir(bdir):
    for root, _, files in sorted(os.walk(bdir)):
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
                        "content": "{\"status\":\"valid\",\"key\":\"vault/share-rounding\",\"feedback\":\"initial rounding poc\"}"
                    }
                }],
                "usage": { "prompt_tokens": 100, "completion_tokens": 20 }
            }),
        ),
        (
            200,
            json!({
                "choices": [{
                    "message": {
                        "content": "{\"status\":\"invalid\",\"feedback\":\"duplicate of R-1 (vault/share-rounding)\"}"
                    }
                }],
                "usage": { "prompt_tokens": 120, "completion_tokens": 20 }
            }),
        ),
        (
            200,
            json!({
                "choices": [{
                    "message": {
                        "content": "{\"status\":\"valid\",\"key\":\"vault/share-rounding\",\"withdraws\":[true,1],\"feedback\":\"stronger full drain poc\"}"
                    }
                }],
                "usage": { "prompt_tokens": 140, "completion_tokens": 20 }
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
test "$SMENOS_BATON" = "/baton"
test "$SMENOS_PROXY_SOCKET" = "/run/smenos-proxy.sock"
test -S /run/smenos-proxy.sock
test -d /baton
test ! -e "{auth}"
test ! -e "{run_cfg}"
test ! -e "{journal}"
if (echo forged > /baton/forged.json) 2>/dev/null; then
    echo "baton dir was writable" >&2
    exit 2
fi
if chmod 000 /run/smenos-proxy.sock 2>/dev/null; then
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
    c = UnixHTTP("/run/smenos-proxy.sock")
    c.request(method, path, body=b"{{}}", headers={{"Content-Type": "application/json", "Authorization": "Bearer spoof"}})
    r = c.getresponse()
    r.read()
    c.close()
    if r.status != 403:
        sys.stderr.write(f"expected 403 for {{method}} {{path}}, got {{r.status}}\n")
        sys.exit(2)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5)
s.connect("/run/smenos-proxy.sock")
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
            "judge_model",
            json!({
                "provider": "openrouter",
                "model": "test-judge",
                "account": "openrouter-judge",
                "api_base": format!("http://127.0.0.1:{api_port}/api/v1"),
                "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
                "timeout_seconds": 30,
            }),
        )
        .with("judge_budget_dollars", json!(5.0))
        .judge_json(json!({
            "command": judge_cmd,
            "sandbox": "bwrap",
            "objective": { "kind": "catalog" },
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        }));
    swarm.ended("judge_usage_limit");

    assert_eq!(trap_hits.load(std::sync::atomic::Ordering::SeqCst), 0);

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "{r1}");
    assert_eq!(r1["withdrawn_by"], 3, "{r1}");

    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "invalid", "{r2}");

    let r3 = swarm.result("1", 3);
    assert_eq!(r3["verdict"], "valid", "{r3}");
    assert_eq!(r3["key"], "vault/share-rounding");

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
                            "text": "{\"status\":\"valid\",\"key\":\"vault/oauth-bug\",\"feedback\":\"ok via refreshed oauth\"}"
                        }]
                    }],
                    "usage": { "input_tokens": 50, "output_tokens": 10 }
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
            "judge_model",
            json!({
                "provider": "openai-responses",
                "model": "gpt-test",
                "account": "openai-judge",
                "api_base": format!("http://127.0.0.1:{openai_port}/v1"),
                "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            }),
        )
        .with("judge_budget_dollars", json!(5.0))
        .judge_json(json!({
            "command": r#"test "$SMENOS_PROXY_SOCKET" = "/run/smenos-proxy.sock" && test "$SMENOS_JUDGE_PROVIDER" = "openai-responses" && test "$SMENOS_JUDGE_MODEL" = "gpt-test" && python3 "$PACKAGE/judge/judge.py""#,
            "sandbox": "bwrap",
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
    assert_eq!(oauth_swarm.result("1", 1)["key"], "vault/oauth-bug");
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
                "judge_model",
                json!({
                    "provider": "openrouter",
                    "model": "openai/gpt-5",
                    "api_base": "https://openrouter.ai/api/v1",
                    "account": "openrouter",
                    "timeout_seconds": timeout_seconds,
                }),
            )
            .with("judge_budget_dollars", json!(5.0))
            .refused();
        assert!(
            err.contains("judge_model.timeout_seconds")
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
            "judge-time-limit-near-instant-max",
            json!({
                "command": "echo '{\"status\":\"valid\",\"score\":1}'",
                "sandbox": "bwrap",
                "objective": {"kind": "single-direction", "direction": "lower"},
                "time_limit_seconds": near_instant_max,
                "memory_bytes": 67108864,
            }),
            "time_limit_seconds",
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
