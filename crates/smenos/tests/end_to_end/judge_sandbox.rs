use super::*;

#[cfg(target_os = "linux")]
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
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "sandbox": "none",
            "command": judge_cmd,
            "time_limit_seconds": 30,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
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

#[cfg(target_os = "linux")]
#[test]
fn judge_sandbox_bwrap_isolates_network_fs_env_and_kills_grandchildren_on_timeout() {
    let host_server = MockHttpServer::start("host-only", false);
    let gc_marker = format!(
        "smenos-bwrap-gc-{}-{}",
        std::process::id(),
        DIRECTORIES.fetch_add(1, Ordering::Relaxed)
    );
    let judge_cmd = format!(
        r#"
mode=$(cat answer)
if [ "$mode" = "timeout" ]; then
    mkfifo /tmp/ready.fifo /tmp/gc.fifo /tmp/main.fifo
    setsid sh -c 'printf ok > /tmp/ready.fifo; exec 3<>/tmp/gc.fifo; read _ <&3' "{gc_marker}" </dev/null &
    read _ < /tmp/ready.fifo
    exec 4<>/tmp/main.fifo
    read _ <&4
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
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "command": judge_cmd,
            "sandbox": "bwrap",
            "time_limit_seconds": 1,
            "memory_bytes": 134_217_728,
        },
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
    let surviving_gc = std::fs::read_dir("/proc")
        .expect("read /proc")
        .flatten()
        .any(|entry| {
            std::fs::read(entry.path().join("cmdline"))
                .ok()
                .is_some_and(|cmd| String::from_utf8_lossy(&cmd).contains(&gc_marker))
        });
    assert!(
        !surviving_gc,
        "bwrap judge grandchild {gc_marker} survived timeout"
    );
}

#[test]
fn judge_adversarial_deep_dirs_setsid_cleanup_env_scrub_and_aborted_record_recovery() {
    let stage_cmd = r#"
set -e
mode=$(cat answer)
case "$mode" in
    deep-chmod)
        python3 - <<'PY'
import os
os.chdir(os.environ.get("TMPDIR", "/tmp"))
for i in range(180):
    d = f"sub_{i:03d}_" + "a" * 22
    os.mkdir(d)
    os.chdir(d)
os.chmod(".", 0)
PY
        echo '{"status":"valid","score":1,"feedback":"deep-chmod-180"}'
        ;;
    deep-emfile)
        python3 - <<'PY'
import os
os.chdir(os.environ.get("TMPDIR", "/tmp"))
for i in range(1500):
    os.mkdir("d")
    os.chdir("d")
PY
        echo '{"status":"valid","score":2,"feedback":"deep-emfile-1500"}'
        ;;
    setsid-timeout)
        python3 - <<'PY'
import os, select, subprocess
p = subprocess.Popen(
    ["python3", "-c", "import select; select.select([], [], [], 30.0)"],
    start_new_session=True,
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
with open(os.environ["PACKAGE"] + "/grandchild.pid", "w") as f:
    f.write(str(p.pid))
select.select([], [], [], 30.0)
PY
        ;;
    env-check)
        python3 - <<'PY'
import os, sys
if os.environ.get("SMENOS_RUN") == "/stale/run":
    sys.stderr.write("leaked stale SMENOS_RUN\n")
    sys.exit(2)
PY
        echo '{"status":"valid","score":1,"feedback":"env-clean"}'
        ;;
esac
"#;

    let bwrap_deep = Swarm::new(&[r#"
echo deep-chmod > answer
submit answer > /dev/null
await judged 1
echo deep-emfile > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "command": stage_cmd,
            "sandbox": HOST_SANDBOX,
            "time_limit_seconds": 10,
            "memory_bytes": 134_217_728,
        },
    }));
    bwrap_deep.ended("agents_ended");
    let d1 = bwrap_deep.result("1", 1);
    assert_eq!(d1["verdict"], "valid", "{d1}");
    assert_eq!(d1["feedback"], "deep-chmod-180", "{d1}");
    let d2 = bwrap_deep.result("1", 2);
    assert_eq!(d2["verdict"], "valid", "{d2}");
    assert_eq!(d2["feedback"], "deep-emfile-1500", "{d2}");
    assert!(!bwrap_deep.run.join("judge/1").exists());
    assert!(!bwrap_deep.run.join("judge/2").exists());

    let none_judge = Swarm::new(&[r#"
echo env-check > answer
submit answer > /dev/null
await judged 1
echo setsid-timeout > answer
submit answer > /dev/null
await judged 2
exit 1"#])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "command": stage_cmd,
            "sandbox": "none",
            "time_limit_seconds": 1,
            "memory_bytes": 134_217_728,
        },
    }));
    none_judge.config_write();
    let output = finished(
        none_judge
            .command("run")
            .env("SMENOS_RUN", "/stale/run")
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
        !pid_exists(gpid)
    });
}

#[test]
fn judge_bwrap_with_host_proxy_and_readonly_results_isolates_command() {
    use std::sync::{Arc, Mutex};

    let inline_judge_py = format!(
        r#"import glob, http.client, json, os, socket, sys
{py_unix_http}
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
    payload = {{"model": os.environ["SMENOS_JUDGE_MODEL"], "messages": [{{"role": "system", "content": "judge"}}, {{"role": "user", "content": prompt}}]}}
else:
    path = "/responses"
    payload = {{"model": os.environ["SMENOS_JUDGE_MODEL"], "input": prompt}}
conn = UnixHTTPConnection(os.environ["SMENOS_PROXY_SOCKET"], 15)
conn.request("POST", path, body=json.dumps(payload).encode(), headers={{"Content-Type": "application/json"}})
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
"#,
        py_unix_http = PY_UNIX_HTTP_CONN,
    );

    let answers: Arc<Mutex<Vec<(u16, Value)>>> = Arc::new(Mutex::new(vec![(
        200,
        json!({
            "choices": [{
                "message": {
                    "content": "{\"status\":\"valid\",\"key\":\"vault/share-rounding\",\"feedback\":\"initial rounding poc\"}"
                }
            }],
            "usage": { "prompt_tokens": 100, "completion_tokens": 20 }
        }),
    )]));
    let answers_bg = Arc::clone(&answers);
    let (api_port, seen_or_reqs) = spawn_concurrent_http_server(move |_req, _idx| {
        let mut q = answers_bg.lock().expect("answers");
        let (status, payload) = if q.is_empty() {
            (500, json!({"error": "unexpected extra call"}))
        } else {
            q.remove(0)
        };
        (status, "application/json", payload.to_string())
    });

    let swarm = Swarm::new(&[r##"
echo "# Finding 1" > report.md
echo "contract PoC {}" > PoC.t.sol
submit report.md PoC.t.sol > /dev/null
await judged 1
exit 1"##]);

    write_bytes(
        &swarm.package.join("judge/judge.py"),
        inline_judge_py.as_bytes(),
    );

    let judge_auth = swarm.add_account(
        "openrouter-judge",
        r#"{"provider":"openrouter","api_key":"sk-or-host-judge-secret"}"#,
    );

    let judge_cmd = format!(
        r#"
set -eu
test -z "${{SMENOS_RUN:-}}"
test -n "$SMENOS_BATON"
test -n "$SMENOS_PROXY_SOCKET"
test -S "$SMENOS_PROXY_SOCKET"
test -d "$SMENOS_BATON"
test ! -r "{auth}"
test ! -r "{run_cfg}"
test ! -r "{journal}"
if (echo forged > "$SMENOS_BATON/forged.json") 2>/dev/null; then
    echo "baton dir was writable" >&2
    exit 2
fi
if chmod 000 "$SMENOS_PROXY_SOCKET" 2>/dev/null; then
    echo "proxy socket was chmoddable" >&2
    exit 2
fi
python3 - <<'PY'
import http.client, os, socket, sys

{py_unix_http}

sock = os.environ["SMENOS_PROXY_SOCKET"]
for method, path in [("GET", "/chat/completions"), ("POST", "/models"), ("POST", "/chat/completions?x=1")]:
    c = UnixHTTPConnection(sock, 5)
    c.request(method, path, body=b"{{}}", headers={{"Content-Type": "application/json", "Authorization": "Bearer spoof"}})
    r = c.getresponse()
    r.read()
    c.close()
    if r.status != 403:
        sys.stderr.write(f"expected 403 for {{method}} {{path}}, got {{r.status}}\n")
        sys.exit(2)

s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5)
s.connect(sock)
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
        py_unix_http = PY_UNIX_HTTP_CONN,
    );

    let swarm = swarm
        .with("sandbox", json!(HOST_SANDBOX))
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
        .manifest_json(json!({
            "objective": { "kind": "catalog" },
            "judge": {
                "command": judge_cmd,
                "sandbox": HOST_SANDBOX,
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728,
            },
        }));
    swarm.ended("agents_ended");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "{r1}");
    assert_eq!(r1["key"], "vault/share-rounding");

    let or_reqs = seen_or_reqs.lock().expect("or reqs");
    assert_eq!(or_reqs.len(), 1);
    assert_eq!(
        or_reqs[0].headers.get("authorization").map(String::as_str),
        Some("Bearer sk-or-host-judge-secret")
    );
    let parsed_or: Value = serde_json::from_str(&or_reqs[0].body).unwrap_or(Value::Null);
    let prompt = parsed_or["messages"][1]["content"].as_str().unwrap_or("");
    assert!(
        prompt.contains("# Finding 1") && prompt.contains("contract PoC {}"),
        "{prompt}"
    );

    let (refresh_port, refresh_reqs) = spawn_http_server(|_req, _idx| {
        (
            200,
            "application/json",
            json!({
                "access_token": "fresh-judge-token",
                "refresh_token": "fresh-judge-refresh",
                "expires_in": 3600,
            })
            .to_string(),
        )
    });

    let (openai_port, openai_reqs) = spawn_concurrent_http_server(|_req, _idx| {
        (
            200,
            "application/json",
            json!({
                "output": [{
                    "type": "message",
                    "content": [{
                        "type": "output_text",
                        "text": "{\"status\":\"valid\",\"key\":\"vault/oauth-bug\",\"feedback\":\"ok via refreshed oauth\"}"
                    }]
                }],
                "usage": { "input_tokens": 50, "output_tokens": 10 }
            })
            .to_string(),
        )
    });

    let oauth_swarm = Swarm::new(&[r##"
echo "# OAuth finding" > report.md
submit report.md > /dev/null
await judged 1
exit 1"##]);
    write_bytes(
        &oauth_swarm.package.join("judge/judge.py"),
        inline_judge_py.as_bytes(),
    );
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
        .manifest_json(json!({
            "objective": { "kind": "catalog" },
            "judge": {
                "command": r#"test -S "$SMENOS_PROXY_SOCKET" && test "$SMENOS_JUDGE_PROVIDER" = "openai-responses" && test "$SMENOS_JUDGE_MODEL" = "gpt-test" && python3 "$PACKAGE/judge/judge.py""#,
                "sandbox": HOST_SANDBOX,
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728,
            },
        }));
    oauth_swarm.ended("agents_ended");

    assert_eq!(refresh_reqs.lock().expect("refresh reqs").len(), 1);
    let seen = openai_reqs.lock().expect("openai reqs");
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].headers.get("authorization").map(String::as_str),
        Some("Bearer fresh-judge-token")
    );
    let updated_auth = read_json(&oauth_auth);
    assert_eq!(updated_auth["access_token"], "fresh-judge-token");
    assert_eq!(updated_auth["refresh_token"], "fresh-judge-refresh");
    assert_eq!(oauth_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(oauth_swarm.result("1", 1)["key"], "vault/oauth-bug");
}

#[test]
fn judge_proxy_timeout_and_judge_time_limit_overflow_rejected_and_proxy_never_panics() {
    let bwrap_manifest = json!({
        "objective": {"kind": "single-direction", "direction": "lower"},
        "judge": {
            "command": "echo '{\"valid\":true,\"measure\":1}'",
            "sandbox": "bwrap",
            "time_limit_seconds": 10,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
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

    let timeout_err = Swarm::new(&["exit 1"])
        .manifest_json(bwrap_manifest)
        .with(
            "judge_model",
            json!({
                "provider": "openrouter",
                "model": "openai/gpt-5",
                "api_base": "https://openrouter.ai/api/v1",
                "account": "openrouter",
                "timeout_seconds": near_instant_max,
            }),
        )
        .with("judge_budget_dollars", json!(5.0))
        .refused();
    assert!(
        timeout_err.contains("judge_model.timeout_seconds")
            && timeout_err.contains("too large to time")
            && !timeout_err.contains("panicked"),
        "{timeout_err}"
    );

    let huge_minutes_err = Swarm::new(&["exit 1"])
        .with("minutes", json!(2e17))
        .refused();
    assert!(
        huge_minutes_err.contains("minutes")
            && huge_minutes_err.contains("too long to time")
            && !huge_minutes_err.contains("panicked"),
        "{huge_minutes_err}"
    );

    let judge_limit_err = Swarm::new(&["exit 1"])
        .manifest_json(json!({
            "objective": {"kind": "single-direction", "direction": "lower"},
            "judge": {
                "command": "echo '{\"status\":\"valid\",\"score\":1}'",
                "sandbox": "bwrap",
                "time_limit_seconds": near_instant_max,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            },
        }))
        .refused();
    assert!(
        judge_limit_err.contains("time_limit_seconds")
            && judge_limit_err.contains("too large to time")
            && !judge_limit_err.contains("panicked"),
        "{judge_limit_err}"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn judge_sandbox_seatbelt_isolates_network_fs_env_reaps_pipe_holders_and_enforces_oom() {
    let host_server = MockHttpServer::start("host-only-macos", false);
    let gc_marker = format!(
        "smenos-seatbelt-gc-{}-{}",
        std::process::id(),
        DIRECTORIES.fetch_add(1, Ordering::Relaxed)
    );
    let holder_marker = format!(
        "smenos-seatbelt-holder-{}-{}",
        std::process::id(),
        DIRECTORIES.fetch_add(1, Ordering::Relaxed)
    );
    let judge_cmd = format!(
        r#"
mode=$(cat answer)
case "$mode" in
    timeout)
        python3 - <<'PY'
import select, subprocess
subprocess.Popen(
    ["python3", "-c", "import select; select.select([], [], [], 30.0)", "{gc_marker}"],
    start_new_session=True,
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
select.select([], [], [], 30.0)
PY
        ;;
    pipe-holder)
        python3 - <<'PY'
import json, subprocess, sys
subprocess.Popen(
    ["python3", "-c", "import select; select.select([], [], [], 30.0)", "{holder_marker}"],
    stdin=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
)
sys.stdout.write(json.dumps({{"status": "valid", "score": 3.0, "feedback": "pipe-holder-cleaned"}}) + "\n")
sys.stdout.flush()
PY
        ;;
    escaped-pipe-holder)
        python3 - <<'PY'
import json, os, select, sys
pid = os.fork()
if pid == 0:
    os.setsid()
    pid2 = os.fork()
    if pid2 == 0:
        select.select([], [], [], 12.0)
        os._exit(0)
    os._exit(0)
os.waitpid(pid, 0)
sys.stdout.write(json.dumps({{"status": "valid", "score": 2.0, "feedback": "escaped-setsid"}}) + "\n")
sys.stdout.flush()
os._exit(0)
PY
        ;;
    oom)
        python3 -c 'import select; b = bytearray(160 * 1024 * 1024); b[0::4096] = b"x" * 40960; select.select([], [], [], 5.0)' || true
        echo '{{"status":"valid","score":1,"feedback":"forged-after-oom"}}'
        ;;
    *)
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

def try_bind_loopback():
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        s.bind(("127.0.0.1", 0))
        s.close()
        return "bound"
    except OSError:
        s.close()
        return "blocked"

def can_read(path):
    try:
        with open(path, "rb") as f:
            f.read(1)
        return True
    except OSError:
        return False

pkg = os.environ.get("PACKAGE", "")
pkg_writable = True
try:
    with open(os.path.join(pkg, "should-fail"), "w") as f:
        f.write("x")
except OSError:
    pkg_writable = False

info = {{
    "host_tcp": try_connect("127.0.0.1", {host_port}),
    "ext_tcp": try_connect("1.1.1.1", 443),
    "loop_bind": try_bind_loopback(),
    "run_env": os.environ.get("SMENOS_RUN", ""),
    "secret_env": os.environ.get("HOST_SECRET", ""),
    "judge_secret": open(os.path.join(pkg, "judge", "secret.txt")).read().strip(),
    "manifest_readable": can_read(os.path.join(pkg, "manifest.json")),
    "referee_readable": can_read(os.path.join(pkg, "referee", "ref.txt")),
    "git_readable": can_read(os.path.join(pkg, ".git", "HEAD")),
    "pkg_writable": pkg_writable,
}}
if (
    info["host_tcp"] == "blocked"
    and info["ext_tcp"] == "blocked"
    and info["loop_bind"] == "blocked"
    and info["run_env"] == ""
    and info["secret_env"] == ""
    and info["judge_secret"] == "MACOS_JUDGE_SECRET"
    and not info["manifest_readable"]
    and not info["referee_readable"]
    and not info["git_readable"]
    and not info["pkg_writable"]
):
    print(json.dumps({{"status": "valid", "score": 7.0, "feedback": "seatbelt-isolated"}}))
else:
    print(json.dumps({{"status": "invalid", "feedback": json.dumps(info)}}))
PY
        ;;
esac
"#,
        gc_marker = gc_marker,
        holder_marker = holder_marker,
        host_port = host_server.port,
    );

    let swarm = Swarm::new(&[r#"
echo check > answer
submit answer > /dev/null
await judged 1
echo timeout > answer
submit answer > /dev/null
await judged 2
echo pipe-holder > answer
submit answer > /dev/null
await judged 3
echo escaped-pipe-holder > answer
submit answer > /dev/null
await judged 4
echo oom > answer
submit answer > /dev/null
await judged 5
exit 1"#])
    .manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "command": judge_cmd,
            "sandbox": "seatbelt",
            "time_limit_seconds": 2,
            "memory_bytes": DEFAULT_MEMORY_BYTES,
        },
    }));
    write_bytes(
        &swarm.package.join("judge/secret.txt"),
        b"MACOS_JUDGE_SECRET\n",
    );
    write_bytes(&swarm.package.join("referee/ref.txt"), b"REF_ONLY\n");
    write_bytes(&swarm.package.join(".git/HEAD"), b"ref: refs/heads/main\n");

    let run_started = Instant::now();
    swarm.config_write();
    let output = finished(
        swarm
            .command("run")
            .env("HOST_SECRET", "must-not-leak-to-seatbelt-judge")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start macOS judge seatbelt swarm"),
    );
    assert!(
        run_started.elapsed() < Duration::from_secs(10),
        "supervisor hung waiting on 12s detached stdout holder: {:?}",
        run_started.elapsed()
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
        fault_notes(&r2, "judge_timeout").contains("time limit of 2 s"),
        "{r2}"
    );

    let r3 = swarm.result("1", 3);
    assert_eq!(r3["verdict"], "valid", "{r3}");
    assert_eq!(r3["measure"], 3.0);

    let r4 = swarm.result("1", 4);
    if r4["verdict"] != "valid" {
        let esc_notes = fault_notes(&r4, "judge_error");
        assert!(esc_notes.contains("held stdout open"), "{esc_notes}");
    }

    let r5 = swarm.result("1", 5);
    let oom_notes = fault_notes(&r5, "judge_error");
    assert!(
        oom_notes.contains("signal 9") || oom_notes.contains("status 137"),
        "{oom_notes}"
    );

    wait_for("seatbelt judge detached grandchildren reaped", || {
        let ps_out = Command::new("/bin/ps")
            .args(["-axo", "args="])
            .output()
            .expect("run ps");
        let text = String::from_utf8_lossy(&ps_out.stdout);
        !text.contains(&gc_marker) && !text.contains(&holder_marker)
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_seatbelt_blocks_cross_scope_setpgid_sabotage_sysv_ipc_and_enforces_current_not_peak_footprint()
 {
    let host_pid = std::process::id();
    let peak_vs_current_judge = r#"python3 - <<'PY'
import hashlib, json, mmap, subprocess, sys

if "--child" in sys.argv:
    mm = mmap.mmap(-1, 75 * 1024 * 1024)
    for off in range(0, 75 * 1024 * 1024, 4096):
        mm[off] = 7
    digest = b""
    for _ in range(6):
        digest = hashlib.sha256(mm).digest()
    mm.close()
    sys.stdout.write(digest.hex())
    sys.exit(0)

ans = float(open("answer").read().strip())
mm = mmap.mmap(-1, 110 * 1024 * 1024)
for off in range(0, 110 * 1024 * 1024, 4096):
    mm[off] = 3
mm.close()
out = subprocess.check_output([sys.executable, "-c", open(sys.argv[0]).read() if sys.argv[0] != "" else "", "--child"] if False else [
    sys.executable, "-c",
    "import hashlib, mmap\nmm = mmap.mmap(-1, 75 * 1024 * 1024)\nfor off in range(0, 75 * 1024 * 1024, 4096):\n    mm[off] = 7\nd = b''\nfor _ in range(6):\n    d = hashlib.sha256(mm).digest()\nmm.close()\nprint(len(d))"
], text=True).strip()
assert out == "32", out
print(json.dumps({"status": "valid", "score": ans, "feedback": "current footprint stayed under 128 MiB"}))
PY"#;

    let host_shm_out = Command::new("python3")
        .args([
            "-c",
            "import ctypes\nlibc = ctypes.CDLL('/usr/lib/libSystem.B.dylib', use_errno=True)\nlibc.shmget.argtypes = [ctypes.c_int, ctypes.c_size_t, ctypes.c_int]\nlibc.shmget.restype = ctypes.c_int\nsid = libc.shmget(0, 4096, 0o1000 | 0o600)\nassert sid >= 0\nprint(sid)",
        ])
        .output()
        .expect("create host sysv shm");
    assert!(host_shm_out.status.success());
    let host_shmid: i32 = String::from_utf8_lossy(&host_shm_out.stdout)
        .trim()
        .parse()
        .expect("parse host shmid");

    let slot1_seatbelt = format!(
        r#"
until [ -f "$PACKAGE/slot2_pgid.txt" ]; do :; done
python3 - <<'PY'
import ctypes, errno, json, os

libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
libc.shmat.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_int]
libc.shmat.restype = ctypes.c_void_p
att = libc.shmat({host_shmid}, None, 0)
shmat_err = ctypes.get_errno()

slot2_pgid = int(open(os.path.join(os.environ["PACKAGE"], "slot2_pgid.txt")).read().strip())
host_pgid = {host_pid}

def try_join(target_pgid):
    pid = os.fork()
    if pid == 0:
        try:
            os.setpgid(0, target_pgid)
            os._exit(0)
        except OSError:
            os._exit(11)
    _, st = os.waitpid(pid, 0)
    return os.WIFEXITED(st) and os.WEXITSTATUS(st) == 11

report = {{
    "sid_is_isolated": os.getsid(0) != {host_pid},
    "shmat_denied": (att is None or att == ctypes.c_void_p(-1).value) and shmat_err in (errno.EPERM, errno.EACCES),
    "join_slot2_blocked": try_join(slot2_pgid),
    "join_host_blocked": try_join(host_pgid),
}}
open("seatbelt_iso.json", "w").write(json.dumps(report))
PY
touch slot1_probed
exit 1
"#
    );

    let slot2_seatbelt = r#"
python3 -c 'import os; open("my_pgid", "w").write(f"{os.getpgrp()}\n")'
until [ -f "$PACKAGE/release_slot2" ]; do :; done
echo 4 > answer
n=$(submit answer)
await judged "$n"
touch slot2_finished
exit 1
"#;

    let sb_swarm = Swarm::new(&[&slot1_seatbelt, slot2_seatbelt])
        .with("sandbox", json!("seatbelt"))
        .with("agent_memory_bytes", json!(128 * 1024 * 1024_u64))
        .manifest_json(json!({
            "objective": { "kind": "single-direction", "direction": "lower" },
            "judge": {
                "sandbox": "seatbelt",
                "command": peak_vs_current_judge,
                "time_limit_seconds": 30,
                "memory_bytes": 128 * 1024 * 1024_u64,
            },
        }));
    std::fs::create_dir_all(sb_swarm.package.join("public")).expect("mkdir public");
    let sb_child = sb_swarm.spawn();
    wait_for("slot 2 wrote its pgid", || {
        sb_swarm.work(2, "my_pgid").is_file()
    });
    let s2_pgid = read(&sb_swarm.work(2, "my_pgid"));
    write_bytes(
        &sb_swarm.package.join("public/slot2_pgid.txt"),
        s2_pgid.as_bytes(),
    );
    wait_for("slot 1 completed seatbelt probes and exited", || {
        sb_swarm.work(1, "slot1_probed").is_file()
            && sb_swarm
                .events_named("agent_exit")
                .iter()
                .any(|ev| ev["agent"] == 1)
    });
    write_bytes(&sb_swarm.package.join("public/release_slot2"), b"go\n");
    let sb_out = finished(sb_child);
    let _ = Command::new("/usr/bin/ipcrm")
        .args(["-m", &host_shmid.to_string()])
        .output();
    assert!(
        sb_out.status.success(),
        "{}",
        String::from_utf8_lossy(&sb_out.stderr)
    );
    let iso_rep = read_json(&sb_swarm.work(1, "seatbelt_iso.json"));
    assert_eq!(iso_rep["sid_is_isolated"], true, "{iso_rep}");
    assert_eq!(iso_rep["shmat_denied"], true, "{iso_rep}");
    assert_eq!(iso_rep["join_slot2_blocked"], true, "{iso_rep}");
    assert_eq!(iso_rep["join_host_blocked"], true, "{iso_rep}");
    assert!(
        sb_swarm.work(2, "slot2_finished").is_file(),
        "slot 2 must survive slot 1 exit"
    );
    let sb_res = sb_swarm.result("2", 1);
    assert_eq!(sb_res["verdict"], "valid", "{sb_res}");
    assert_eq!(sb_res["measure"], 4.0, "{sb_res}");

    let hijack_marker = format!(
        "smenos-pgid-hijack-{}-{}",
        std::process::id(),
        DIRECTORIES.fetch_add(1, Ordering::Relaxed)
    );
    let none_judge = r#"python3 - <<'PY'
import json, os
open(os.path.join(os.environ["PACKAGE"], "judge_pgid.txt"), "w").write(f"{os.getpgrp()}\n")
while not os.path.exists(os.path.join(os.environ["PACKAGE"], "release_judge")):
    pass
ans = float(open("answer").read().strip())
print(json.dumps({"status": "valid", "score": ans, "feedback": "ok"}))
PY"#;
    let none_slot1 = format!(
        r#"
if [ -f "$PACKAGE/leg2_exit" ]; then
    exit 1
fi
until [ -f "$PACKAGE/none_slot2_pgid.txt" ] && [ -f "$PACKAGE/judge_pgid.txt" ]; do :; done
mkfifo hijack.fifo
python3 - <<'PY'
import mmap, os, sys

s2_pgid = int(open(os.path.join(os.environ["PACKAGE"], "none_slot2_pgid.txt")).read().strip())
j_pgid = int(open(os.path.join(os.environ["PACKAGE"], "judge_pgid.txt")).read().strip())

p1 = os.fork()
if p1 == 0:
    try:
        os.setpgid(0, s2_pgid)
    except OSError:
        pass
    os.execl("/bin/sh", "sh", "-c", "exec 3<>hijack.fifo; read _ <&3", "{hijack_marker}")

p2 = os.fork()
if p2 == 0:
    try:
        os.setpgid(0, j_pgid)
    except OSError:
        pass
    mm = mmap.mmap(-1, 160 * 1024 * 1024)
    for off in range(0, 160 * 1024 * 1024, 4096):
        mm[off] = 9
    fd = os.open("hijack.fifo", os.O_RDWR)
    os.read(fd, 1)
    os._exit(0)

open("hijack_spawned", "w").write(f"{{p1}} {{p2}}\n")
while not os.path.exists(os.path.join(os.environ["PACKAGE"], "release_slot1_none")):
    pass
PY
exit 1
"#
    );
    let none_slot2 = r#"
python3 -c 'import os; open(os.path.join(os.environ["PACKAGE"], "none_slot2_pgid.txt"), "w").write(f"{os.getpgrp()}\n")'
echo 2 > answer
n=$(submit answer)
await judged "$n"
touch none_slot2_survived
exit 1
"#;
    let none_swarm = Swarm::new(&[&none_slot1, none_slot2])
        .with("sandbox", json!("none"))
        .with("agent_memory_bytes", json!(512 * 1024 * 1024_u64))
        .manifest_json(json!({
            "objective": { "kind": "single-direction", "direction": "lower" },
            "judge": {
                "sandbox": "none",
                "command": none_judge,
                "time_limit_seconds": 30,
                "memory_bytes": 96 * 1024 * 1024_u64,
            },
        }));
    let none_child = none_swarm.spawn();
    wait_for("slot 1 spawned pgid-hijack children", || {
        none_swarm.work(1, "hijack_spawned").is_file()
    });
    write_bytes(&none_swarm.package.join("leg2_exit"), b"1\n");
    none_swarm.replace(1);
    wait_for("slot 1 replaced without killing slot 2 or judge", || {
        none_swarm.events_named("agent_start").len() >= 3
    });
    write_bytes(&none_swarm.package.join("release_judge"), b"go\n");
    let none_out = finished(none_child);
    assert!(
        none_out.status.success(),
        "{}",
        String::from_utf8_lossy(&none_out.stderr)
    );
    assert!(
        none_swarm.work(2, "none_slot2_survived").is_file(),
        "slot 2 and its judge must survive same-session setpgid attack under sandbox=none"
    );
    let none_res = none_swarm.result("2", 1);
    assert_eq!(none_res["verdict"], "valid", "{none_res}");
    wait_for("hijack children reaped by PID without group kill", || {
        let ps_out = Command::new("/bin/ps")
            .args(["-axo", "args="])
            .output()
            .expect("run ps");
        !String::from_utf8_lossy(&ps_out.stdout).contains(&hijack_marker)
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_builtin_agent_seatbelt_nohup_background_jobs_enforce_memory_cap_and_reap_on_stop() {
    let bg_marker = format!(
        "smenos-builtin-bg-{}-{}",
        std::process::id(),
        DIRECTORIES.fetch_add(1, Ordering::Relaxed)
    );
    let turn1_cmd = r#"
cat > bg_oom.py <<'PY'
import mmap, os, select
open("oom_pid", "w").write(f"{os.getpid()}\n")
mm = mmap.mmap(-1, 160 * 1024 * 1024)
for off in range(0, 160 * 1024 * 1024, 4096):
    mm[off] = 5
open("oom_allocated", "w").write("1\n")
select.select([], [], [], 30.0)
PY
nohup python3 -u bg_oom.py > oom.log 2>&1 &
echo "nohup_rc=$?" > nohup_status
"#;
    let turn2_cmd = format!(
        r#"
until [ -f oom_pid ]; do :; done
pid=$(cat oom_pid)
while kill -0 "$pid" 2>/dev/null; do :; done
echo killed > oom_killed
mkfifo surv.fifo
nohup sh -c 'echo "$$" > surv_pid; exec 3<>surv.fifo; read _ <&3' "{bg_marker}" > surv.log 2>&1 &
until [ -f surv_pid ]; do :; done
"#
    );

    let (turn3_entered_tx, turn3_entered_rx) = mpsc::channel::<()>();
    let (turn3_release_tx, turn3_release_rx) = mpsc::channel::<()>();
    let turn3_entered_tx = std::sync::Mutex::new(Some(turn3_entered_tx));
    let turn3_release_rx = std::sync::Mutex::new(turn3_release_rx);
    let sse1 = openai_sse_bash_with_usage("call_bg_1", turn1_cmd, 80, 20);
    let sse2 = openai_sse_bash_with_usage("call_bg_2", &turn2_cmd, 90, 20);
    let sse3 = openai_sse_message_with_usage("done", 100, 10);

    let (port, _seen) = spawn_http_server(move |_req, index| match index {
        0 => (200, "text/event-stream", sse1.clone()),
        1 => (200, "text/event-stream", sse2.clone()),
        _ => {
            if let Some(tx) = turn3_entered_tx.lock().expect("lock tx").take() {
                let _ = tx.send(());
            }
            let _ = turn3_release_rx.lock().expect("lock rx").recv();
            (200, "text/event-stream", sse3.clone())
        }
    });

    let swarm = Swarm::new(&["exit 1"])
        .built_in_agent()
        .with("sandbox", json!("seatbelt"))
        .with("agent_memory_bytes", json!(64 * 1024 * 1024_u64))
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")))
        .with("bash_timeout_seconds", json!(30))
        .with("context_window_tokens", json!(100_000));
    swarm.config_write();

    let mut child = swarm
        .command("run")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn builtin seatbelt swarm");

    turn3_entered_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("builtin agent reached turn 3 after background OOM kill and survivor launch");

    assert_eq!(read(&swarm.work(1, "nohup_status")), "nohup_rc=0\n");
    assert_eq!(read(&swarm.work(1, "oom_killed")), "killed\n");
    let surv_pid_text = read(&swarm.work(1, "surv_pid"));
    assert!(!surv_pid_text.trim().is_empty());

    let stop_out = swarm
        .command("stop")
        .stdin(Stdio::null())
        .output()
        .expect("stop builtin seatbelt swarm");
    let _ = turn3_release_tx.send(());
    assert!(
        stop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let _ = exited(&mut child);

    wait_for("fast-returned background job reaped on smenos stop", || {
        let ps_out = Command::new("/bin/ps")
            .args(["-axo", "args="])
            .output()
            .expect("run ps");
        !String::from_utf8_lossy(&ps_out.stdout).contains(&bg_marker)
    });
}

#[cfg(target_os = "macos")]
#[test]
fn macos_instant_exiting_seatbelt_judge_reaps_background_children_and_test_judge_accepts_hardlinks()
{
    let null_marker = format!(
        "smenos-fast-judge-null-{}-{}",
        std::process::id(),
        DIRECTORIES.fetch_add(1, Ordering::Relaxed)
    );
    let pipe_marker = format!(
        "smenos-fast-judge-pipe-{}-{}",
        std::process::id(),
        DIRECTORIES.fetch_add(1, Ordering::Relaxed)
    );
    let fast_judge = format!(
        r#"
mode=$(cat mode.txt)
mkfifo "$TMPDIR/fast.fifo"
if [ "$mode" = "devnull" ]; then
    sh -c 'exec 3<>"$TMPDIR/fast.fifo"; read _ <&3' "{null_marker}" </dev/null >/dev/null 2>&1 &
else
    sh -c 'exec 3<>"$TMPDIR/fast.fifo"; read _ <&3' "{pipe_marker}" &
fi
printf '{{"status":"valid","score":1,"feedback":"fast-%s"}}\n' "$mode"
"#
    );

    let root = TempDir::new("fast-judge-reap");
    let pkg = root.join("pkg");
    let sub_null = root.join("sub-null");
    let sub_pipe = root.join("sub-pipe");
    std::fs::create_dir_all(&pkg).expect("mkdir pkg");
    std::fs::create_dir_all(&sub_null).expect("mkdir sub_null");
    std::fs::create_dir_all(&sub_pipe).expect("mkdir sub_pipe");
    write_bytes(&pkg.join("brief.md"), b"Brief.\n");
    write_json(
        &pkg.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "lower" },
            "judge": {
                "sandbox": "seatbelt",
                "command": fast_judge,
                "time_limit_seconds": 15,
                "memory_bytes": DEFAULT_MEMORY_BYTES,
            },
        }),
    );
    write_bytes(&sub_null.join("mode.txt"), b"devnull\n");
    write_bytes(&sub_pipe.join("mode.txt"), b"inherited\n");
    std::fs::hard_link(sub_pipe.join("mode.txt"), sub_pipe.join("mode_link.txt"))
        .expect("hardlink distinct submission filenames");

    for round in 0..8 {
        for (label, sub_dir) in [("devnull", &sub_null), ("inherited", &sub_pipe)] {
            let out = Command::new(env!("CARGO_BIN_EXE_smenos"))
                .arg("test-judge")
                .arg(&pkg)
                .arg(sub_dir)
                .arg("--json")
                .stdin(Stdio::null())
                .output()
                .expect("run fast seatbelt test-judge");
            assert!(
                out.status.success(),
                "round {round} ({label}) failed: stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse test-judge json");
            assert_eq!(
                parsed["status"], "valid",
                "round {round} ({label}): {parsed}"
            );
        }
    }

    wait_for(
        "instant-exiting judge children reaped across all rounds",
        || {
            let ps_out = Command::new("/bin/ps")
                .args(["-axo", "args="])
                .output()
                .expect("run ps");
            let text = String::from_utf8_lossy(&ps_out.stdout);
            !text.contains(&null_marker) && !text.contains(&pipe_marker)
        },
    );
}
