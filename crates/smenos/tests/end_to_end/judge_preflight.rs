use super::*;

#[test]
fn judge_preflight_validation_and_snapshot_recording() {
    for (name, preflight, expected) in [
        (
            "empty-command",
            json!({
                "command": "  \n\t ",
                "time_limit_seconds": 5,
                "memory_bytes": 67108864,
            }),
            "preflight.command",
        ),
        (
            "zero-time",
            json!({
                "command": "exit 0",
                "time_limit_seconds": 0,
                "memory_bytes": 67108864,
            }),
            "preflight",
        ),
        (
            "zero-memory",
            json!({
                "command": "exit 0",
                "time_limit_seconds": 5,
                "memory_bytes": 0,
            }),
            "preflight",
        ),
        (
            "unknown-field",
            json!({
                "command": "exit 0",
                "time_limit_seconds": 5,
                "memory_bytes": 67108864,
                "sandbox": "bwrap",
            }),
            "unknown field",
        ),
        (
            "u64-max-time",
            json!({
                "command": "exit 0",
                "time_limit_seconds": u64::MAX,
                "memory_bytes": 67108864,
            }),
            "too large to time",
        ),
        (
            "i64-max-time",
            json!({
                "command": "exit 0",
                "time_limit_seconds": i64::MAX as u64,
                "memory_bytes": 67108864,
            }),
            "too large to time",
        ),
    ] {
        let swarm = Swarm::new(&["exit 1"])
            .starting_record("10\n")
            .judge_json(json!({
                "sandbox": "none",
                "command": JUDGE,
                "objective": {"kind": "single-direction", "direction": "lower"},
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
                "preflight": preflight,
            }));
        let err = swarm.refused();
        assert!(
            err.contains(expected) && !err.contains("panicked"),
            "{name}: {err}"
        );
    }

    let bad_record = Swarm::new(&["exit 1"])
        .starting_record("bad\n")
        .judge_json(json!({
            "sandbox": "none",
            "command": r#"touch "$PACKAGE/judge-ran"; echo '{"valid":true,"measure":1,"notes":"ok"}'"#,
            "objective": {"kind": "single-direction", "direction": "lower"},
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
            "preflight": {
                "command": r#"echo '{"valid":false,"notes":"starting record failed schema"}'; exit 1"#,
                "time_limit_seconds": 10,
                "memory_bytes": 67108864,
            },
        }));
    let bad_record_err = bad_record.refused();
    assert!(
        bad_record_err.contains("starting record failed schema")
            && bad_record_err.contains("failure_reason: preflight"),
        "{bad_record_err}"
    );
    assert!(
        !bad_record.package.join("judge-ran").exists(),
        "judge.command must never run when starting record fails preflight"
    );

    let ok_swarm = Swarm::new(&[r#"
echo 5 > answer
submit answer > /dev/null
await judged 1
exit 1"#])
    .starting_record("10\n")
    .judge_json(json!({
        "sandbox": "none",
        "command": JUDGE,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 10,
        "memory_bytes": 67108864,
        "preflight": {
            "command": "test -s answer",
            "time_limit_seconds": 7,
            "memory_bytes": 67108864,
        },
    }));
    ok_swarm.ended("agents_ended");
    assert!(!ok_swarm.run.join("parts").exists());
    assert_eq!(ok_swarm.result("1", 1)["verdict"], "valid");
    assert_judge_dir_empty(&ok_swarm);
}

#[test]
fn judge_preflight_fast_rejects_bad_submissions_while_llm_judge_slot_is_busy() {
    let preflight_cmd = r#"v=$(cat answer)
case "$v" in
  bad-json)
    echo '{"valid":false,"notes":"missing PoC.t.sol"}'
    exit 1
    ;;
  bad-stderr)
    echo "syntax error in report" >&2
    exit 2
    ;;
  bad-exit3)
    echo "not a judge usage limit" >&2
    exit 3
    ;;
  *)
    exit 0
    ;;
esac"#;
    let judge_cmd = r#"printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/llm_log"
v=$(cat answer)
touch "$PACKAGE/llm-started-$SMENOS_SUBMISSION"
until [ -e "$PACKAGE/open-llm-$SMENOS_SUBMISSION" ]; do sleep 0.02; done
echo "{\"valid\":true,\"measure\":$v,\"notes\":\"llm-ok\"}""#;

    let swarm = Swarm::new(&[r#"
echo 10 > answer; submit answer > /dev/null
await test -e "$PACKAGE/llm-started-1"
echo bad-json > answer; submit answer > /dev/null; await judged 2
echo bad-stderr > answer; submit answer > /dev/null; await judged 3
echo bad-exit3 > answer; submit answer > /dev/null; await judged 4
await judged 1
exit 1"#])
    .with("judge_concurrency", json!(1))
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_cmd,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_cmd,
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        },
    }));

    let child = swarm.spawn();
    wait_for(
        "bad submissions settle while sub 1 still holds LLM slot",
        || {
            swarm.run.join("results/1/2.json").exists()
                && swarm.run.join("results/1/3.json").exists()
                && swarm.run.join("results/1/4.json").exists()
        },
    );
    assert!(
        !swarm.run.join("results/1/1.json").exists(),
        "sub 1 must still be occupying the single LLM judge slot"
    );
    assert!(!swarm.run.join("results-meta").exists());

    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "invalid");
    assert_eq!(r2["failure_reason"], "preflight");
    assert_eq!(r2["notes"], "missing PoC.t.sol");

    let r3 = swarm.result("1", 3);
    assert_eq!(r3["verdict"], "invalid");
    assert_eq!(r3["failure_reason"], "preflight");
    assert!(
        r3["notes"]
            .as_str()
            .expect("notes")
            .contains("syntax error in report"),
        "{r3}"
    );

    let r4 = swarm.result("1", 4);
    assert_eq!(r4["verdict"], "invalid");
    assert_eq!(r4["failure_reason"], "preflight");
    assert!(
        r4["notes"]
            .as_str()
            .expect("notes")
            .contains("not a judge usage limit"),
        "{r4}"
    );

    let inbox_dir = swarm.run.join("agents/1/inbox");
    let inbox_files: Vec<String> = std::fs::read_dir(&inbox_dir)
        .expect("read inbox")
        .map(|entry| {
            let path = entry.expect("inbox entry").path();
            format!(
                "{}:{}",
                path.file_name().expect("name").to_string_lossy(),
                read(&path)
            )
        })
        .collect();
    for number in [2, 3, 4] {
        assert!(
            inbox_files.iter().any(|entry| entry.contains(&format!(
                "-result-{number}.md:Submission {number} is invalid (preflight)"
            ))),
            "missing preflight rejection inbox notice for sub {number}: {inbox_files:?}"
        );
    }

    let live_status = swarm.status();
    assert!(
        live_status.contains("\nsubmissions\t3 (1 pending; preflight=3)\n"),
        "expected 3 settled + 1 pending with preflight=3: {live_status}"
    );
    assert_eq!(
        read(&swarm.package.join("llm_log")),
        "1\n",
        "LLM judge must never be invoked for preflight-rejected submissions"
    );

    std::fs::write(swarm.package.join("open-llm-1"), "").expect("release sub 1");
    let out = finished(child);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(swarm.end()["reason"], "agents_ended");
    assert_eq!(swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm.result("1", 1)["measure"], 10.0);
    assert_eq!(read(&swarm.package.join("llm_log")), "1\n");
    let final_status = swarm.status();
    assert!(
        final_status.contains("\nsubmissions\t4 (preflight=3)\n"),
        "{final_status}"
    );
    let result_events = swarm.events_named("result");
    assert_eq!(result_events.len(), 4);
    assert!(
        result_events
            .iter()
            .filter(|event| event["failure_reason"] == "preflight")
            .count()
            == 3
    );
    assert_judge_dir_empty(&swarm);
}

#[test]
fn judge_preflight_passes_into_command_with_clean_env() {
    let preflight_cmd = r#"if [ "${SMENOS_PREFLIGHT:-}" != "1" ]; then
  echo "missing SMENOS_PREFLIGHT=1" >&2
  exit 1
fi
if [ -n "${SMENOS_RUN:-}" ] || [ -n "${SMENOS_RESULTS:-}" ]; then
  echo "unexpected run or results env" >&2
  exit 1
fi
printf '%s:%s\n' "$SMENOS_SUBMISSION" "$(cat answer)" >> "$PACKAGE/preflight_log"
if [ "$(cat answer)" = "reject" ]; then
  echo '{"valid":false,"notes":"blocked in preflight"}'
  exit 1
fi"#;
    let judge_cmd = r#"if [ -n "${SMENOS_PREFLIGHT:-}" ]; then
  echo '{"valid":false,"notes":"SMENOS_PREFLIGHT leaked into command"}'
  exit 0
fi
printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/judge_log"
m=$(cat answer)
echo "{\"valid\":true,\"measure\":$m,\"notes\":\"judged-$SMENOS_SUBMISSION\"}""#;

    let swarm = Swarm::new(&[r#"
echo reject > answer; submit answer > /dev/null
await judged 1
echo 4 > answer; submit answer > /dev/null
await judged 2
exit 1"#])
    .starting_record("9\n")
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_cmd,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 20,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_cmd,
            "time_limit_seconds": 10,
            "memory_bytes": 67108864,
        },
    }));
    swarm.ended("agents_ended");
    assert_eq!(swarm.result("package", 0)["verdict"], "valid");
    assert_eq!(swarm.result("1", 1)["verdict"], "invalid");
    assert_eq!(swarm.result("1", 1)["failure_reason"], "preflight");
    assert_eq!(swarm.result("1", 1)["notes"], "blocked in preflight");
    assert_eq!(swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["measure"], 4.0);
    assert_eq!(swarm.result("1", 2)["notes"], "judged-2");
    assert_eq!(
        read(&swarm.package.join("preflight_log")),
        "0:9\n1:reject\n2:4\n"
    );
    assert_eq!(read(&swarm.package.join("judge_log")), "0\n2\n");
    assert_judge_dir_empty(&swarm);
}

#[test]
fn judge_preflight_timeout_fails_closed_without_invoking_judge() {
    let preflight_cmd = r#"if [ "$(cat answer)" = "hang" ]; then
  sleep 60 &
  wait
fi
exit 0"#;
    let judge_cmd = r#"printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/judge_log"
echo "{\"valid\":true,\"measure\":$(cat answer),\"notes\":\"ok\"}""#;

    let swarm = Swarm::new(&[r#"
echo hang > answer; submit answer > /dev/null
await judged 1
echo 7 > answer; submit answer > /dev/null
await judged 2
exit 1"#])
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_cmd,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 20,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_cmd,
            "time_limit_seconds": 1,
            "memory_bytes": 67108864,
        },
    }));
    swarm.ended("agents_ended");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "invalid");
    assert_eq!(r1["failure_reason"], "judge_timeout");
    assert!(
        r1["notes"]
            .as_str()
            .expect("notes")
            .contains("preflight.time_limit_seconds"),
        "{r1}"
    );
    assert_eq!(swarm.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm.result("1", 2)["measure"], 7.0);
    assert_eq!(read(&swarm.package.join("judge_log")), "2\n");
    let status = swarm.status();
    assert!(
        status.contains("\nsubmissions\t2 (judge_timeout=1)\n"),
        "{status}"
    );
    assert_judge_dir_empty(&swarm);
}

#[test]
fn judge_preflight_bwrap_enforces_network_proxy_and_readonly_isolation() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let proxy_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock proxy upstream");
    let proxy_port = proxy_listener.local_addr().expect("proxy addr").port();
    let proxy_hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let proxy_hits_bg = Arc::clone(&proxy_hits);
    std::thread::spawn(move || {
        for incoming in proxy_listener.incoming() {
            let Ok(mut stream) = incoming else {
                break;
            };
            let proxy_hits_bg = Arc::clone(&proxy_hits_bg);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    return;
                }
                let mut content_length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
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
                proxy_hits_bg
                    .lock()
                    .expect("lock proxy hits")
                    .push(String::from_utf8_lossy(&body).into_owned());
                let payload = r#"{"ok":true}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            });
        }
    });

    let direct_listener = TcpListener::bind("127.0.0.1:0").expect("bind direct tcp listener");
    let direct_port = direct_listener.local_addr().expect("direct addr").port();
    let direct_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let direct_hits_bg = Arc::clone(&direct_hits);
    std::thread::spawn(move || {
        for incoming in direct_listener.incoming() {
            let Ok(_stream) = incoming else {
                break;
            };
            direct_hits_bg.fetch_add(1, Ordering::Relaxed);
        }
    });

    let swarm_template = Swarm::new(&[r#"
echo reject-me > answer; submit answer > /dev/null
await judged 1
echo 42 > answer; submit answer > /dev/null
await judged 2
exit 1"#]);
    let run_str = swarm_template.run.display().to_string();
    swarm_template.add_account(
        "judge-openai",
        &json!({
            "access_token": "judge-secret-token",
            "refresh_token": "r",
            "client_id": "c",
            "expires_at": 4_102_444_800_u64,
        })
        .to_string(),
    );

    let preflight_cmd = format!(
        r#"python3 - <<'PY'
import json, os, pathlib, socket, sys

assert os.environ.get("SMENOS_PREFLIGHT") == "1", f"SMENOS_PREFLIGHT={{os.environ.get('SMENOS_PREFLIGHT')!r}}"
assert os.environ.get("PACKAGE") == "/package", f"PACKAGE={{os.environ.get('PACKAGE')!r}}"
assert os.environ.get("SMENOS_RUN") is None, "SMENOS_RUN must be unset in preflight"
assert os.environ.get("SMENOS_RESULTS") == "/results", f"SMENOS_RESULTS={{os.environ.get('SMENOS_RESULTS')!r}}"
assert pathlib.Path("/results").is_dir(), "/results must be mounted when mount_results is true"

for key in os.environ:
    assert key != "SMENOS_PROXY_SOCKET" and key != "SMENOS_PROXY_SOCKETS" and not key.startswith("SMENOS_PROXY_SOCKET_"), f"proxy env leaked: {{key}}"
assert not pathlib.Path("/run/smenos-proxy").exists(), "/run/smenos-proxy must not exist in preflight"

for port in ({direct_port}, {proxy_port}):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    s.settimeout(1.0)
    try:
        s.connect(("127.0.0.1", port))
        raise AssertionError(f"host TCP port {{port}} unexpectedly reachable from bwrap preflight")
    except OSError:
        pass
    finally:
        s.close()

for target in ("answer", "created_in_work", "/package/escape", "/results/escape"):
    try:
        with open(target, "a") as fh:
            fh.write("x")
        raise AssertionError(f"write to {{target}} unexpectedly succeeded")
    except OSError:
        pass

for op_name, op in (("unlink", lambda: os.unlink("answer")), ("chmod", lambda: os.chmod("answer", 0o777))):
    try:
        op()
        raise AssertionError(f"{{op_name}} on read-only submission dir unexpectedly succeeded")
    except OSError:
        pass

run_dir = pathlib.Path({run_str:?})
for hidden in (run_dir / "config.json", run_dir / "journal.jsonl", run_dir / "parts"):
    assert not hidden.exists(), f"host run path leaked into preflight: {{hidden}}"

pathlib.Path("/tmp/preflight-scratch").write_text("ok")
(pathlib.Path(os.environ["HOME"]) / "preflight-home").write_text("ok")

content = pathlib.Path("answer").read_text().strip()
if content == "reject-me":
    print(json.dumps({{"valid": False, "notes": "reject-no-spend"}}))
    sys.exit(1)
sys.exit(0)
PY"#
    );

    let judge_cmd = r#"python3 - <<'PY'
import json, os, socket

sock_path = os.environ["SMENOS_PROXY_SOCKET"]
sub = os.environ["SMENOS_SUBMISSION"]
body = json.dumps({"submission": sub}).encode()
req = (
    b"POST /responses HTTP/1.1\r\n"
    b"Host: localhost\r\n"
    b"Content-Type: application/json\r\n"
    + f"Content-Length: {len(body)}\r\nConnection: close\r\n\r\n".encode()
    + body
)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall(req)
resp = b""
while True:
    chunk = s.recv(4096)
    if not chunk:
        break
    resp += chunk
s.close()
assert b"200 OK" in resp, f"unexpected proxy response: {resp!r}"
val = float(open("answer").read().strip())
print(json.dumps({"valid": True, "measure": val, "notes": "proxy-ok"}))
PY"#;

    let swarm = swarm_template
        .with("judge_concurrency", json!(1))
        .with(
            "judge_proxy",
            json!({
                "default": {
                    "provider": "openai-responses",
                    "api_base": format!("http://127.0.0.1:{proxy_port}"),
                    "account": "judge-openai",
                },
                "aux": {
                    "provider": "openai-responses",
                    "api_base": format!("http://127.0.0.1:{proxy_port}"),
                    "account": "judge-openai",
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
            "preflight": {
                "command": preflight_cmd,
                "time_limit_seconds": 20,
                "memory_bytes": 134217728,
            },
        }));
    let config_before = swarm.config.to_string();
    swarm.ended("agents_ended");

    let r1 = swarm.result("1", 1);
    assert_eq!(r1["verdict"], "invalid");
    assert_eq!(r1["failure_reason"], "preflight");
    assert_eq!(r1["notes"], "reject-no-spend");

    let r2 = swarm.result("1", 2);
    assert_eq!(r2["verdict"], "valid");
    assert_eq!(r2["measure"], 42.0);
    assert_eq!(r2["notes"], "proxy-ok");

    let hits = proxy_hits.lock().expect("lock hits");
    assert_eq!(
        hits.as_slice(),
        &[r#"{"submission": "2"}"#.to_owned()],
        "judge_proxy must be called only for passing sub 2, never for preflight or sub 1"
    );
    assert_eq!(
        direct_hits.load(Ordering::Relaxed),
        0,
        "preflight must have no host network access"
    );
    assert_eq!(read(&swarm.run.join("config.json")), config_before);
    assert_eq!(read(&swarm.run.join("results/1/1/answer")), "reject-me\n");
    assert_judge_dir_empty(&swarm);

    let no_results_swarm = Swarm::new(&[r#"
echo 1 > answer; submit answer > /dev/null
await judged 1
exit 1"#])
    .judge_json(json!({
        "command": r#"echo '{"valid":true,"measure":1,"notes":"ok"}'"#,
        "sandbox": "bwrap",
        "mount_results": false,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 20,
        "memory_bytes": 134217728,
        "preflight": {
            "command": r#"if [ -n "${SMENOS_RESULTS:-}" ] || [ -e /results ]; then echo "results mounted unexpectedly" >&2; exit 1; fi"#,
            "time_limit_seconds": 10,
            "memory_bytes": 134217728,
        },
    }));
    no_results_swarm.ended("agents_ended");
    assert_eq!(no_results_swarm.result("1", 1)["verdict"], "valid");
    assert_judge_dir_empty(&no_results_swarm);
}

#[test]
fn judge_preflight_preserves_arrival_order_with_concurrent_recheck_and_out_of_order_preflight() {
    let preflight_a = r#"v=$(cat answer)
case "$v" in
  slow-pass)
    touch "$HOME/started"
    until [ -e /package/open-pre-1 ]; do sleep 0.02; done
    exit 0
    ;;
  fast-pass)
    exit 0
    ;;
  fast-fail)
    echo '{"valid":false,"notes":"bad draft"}'
    exit 1
    ;;
esac"#;
    let judge_a = r#"echo "{\"valid\":true,\"dedup_key\":\"vuln/shared\",\"notes\":\"sub-$SMENOS_SUBMISSION\"}""#;
    let recheck_a = r#"python3 - <<'PY'
import json, os

with open(os.environ["SMENOS_JUDGMENT"]) as fh:
    j = json.load(fh)
with open(os.environ["SMENOS_COMMIT_DELTA"]) as fh:
    delta = json.load(fh)
committed_nums = [entry["number"] for entry in delta["committed"]]
assert committed_nums == [1], f"expected only sub 1 in commit delta, got {committed_nums}"
j["notes"] = f"{j['notes']}:delta={committed_nums}"
print(json.dumps(j))
PY"#;

    let swarm_a = Swarm::new(&[r#"
echo slow-pass > answer; submit answer > /dev/null
await test -e "$SMENOS_RUN/judge/preflight-1/home/started"
echo fast-pass > answer; submit answer > /dev/null
await test -e "$SMENOS_RUN/judge/2"
echo fast-fail > answer; submit answer > /dev/null
await judged 1
await judged 2
await judged 3
exit 1"#])
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "command": judge_a,
        "sandbox": "bwrap",
        "mount_results": true,
        "objective": {"kind": "catalog"},
        "time_limit_seconds": 30,
        "memory_bytes": 134217728,
        "preflight": {
            "command": preflight_a,
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
        "recheck": {
            "command": recheck_a,
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
    }));

    let child_a = swarm_a.spawn();
    wait_for(
        "sub 1 in preflight, sub 2 buffered in ready, sub 3 fast-failed",
        || {
            swarm_a.run.join("judge/preflight-1/home/started").exists()
                && swarm_a.run.join("judge/2").is_dir()
                && !swarm_a.run.join("judge/2/work").exists()
                && swarm_a.run.join("results/1/3.json").exists()
        },
    );
    assert!(
        !swarm_a.run.join("results/1/1.json").exists()
            && !swarm_a.run.join("results/1/2.json").exists(),
        "sub 2 must wait in ready until sub 1 finishes preflight and judging"
    );
    assert_eq!(swarm_a.result("1", 3)["verdict"], "invalid");
    assert_eq!(swarm_a.result("1", 3)["failure_reason"], "preflight");

    std::fs::write(swarm_a.package.join("open-pre-1"), "").expect("open sub 1 preflight");
    let out_a = finished(child_a);
    assert!(
        out_a.status.success(),
        "{}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert_eq!(swarm_a.end()["reason"], "agents_ended");

    assert_eq!(swarm_a.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_a.result("1", 1)["dedup_key"], "vuln/shared");
    assert_eq!(swarm_a.result("1", 1)["notes"], "sub-1");
    assert_eq!(swarm_a.result("1", 2)["verdict"], "invalid");
    assert_eq!(swarm_a.result("1", 2)["failure_reason"], "duplicate_key");
    assert!(
        swarm_a.result("1", 2)["notes"]
            .as_str()
            .expect("notes")
            .contains("R-1")
    );
    let result_order_a: Vec<u64> = swarm_a
        .events_named("result")
        .iter()
        .map(|event| event["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(result_order_a, vec![3, 1, 2]);
    let recheck_nums_a: Vec<u64> = swarm_a
        .events_named("recheck")
        .iter()
        .map(|event| event["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(recheck_nums_a, vec![2]);
    assert_judge_dir_empty(&swarm_a);

    let preflight_b = r#"v=$(cat answer)
if [ "$v" = "slow-fail" ]; then
  touch "$HOME/started"
  until [ -e /package/open-pre-1 ]; do sleep 0.02; done
  echo '{"valid":false,"notes":"sub 1 failed preflight"}'
  exit 1
fi
exit 0"#;
    let swarm_b = Swarm::new(&[r#"
echo slow-fail > answer; submit answer > /dev/null
await test -e "$SMENOS_RUN/judge/preflight-1/home/started"
echo fast-pass > answer; submit answer > /dev/null
await judged 1
await judged 2
exit 1"#])
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "command": judge_a,
        "sandbox": "bwrap",
        "mount_results": true,
        "objective": {"kind": "catalog"},
        "time_limit_seconds": 30,
        "memory_bytes": 134217728,
        "preflight": {
            "command": preflight_b,
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
        "recheck": {
            "command": "cat \"$SMENOS_JUDGMENT\"",
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        },
    }));
    let child_b = swarm_b.spawn();
    wait_for("sub 1 in preflight and sub 2 buffered in ready", || {
        swarm_b.run.join("judge/preflight-1/home/started").exists()
            && swarm_b.run.join("judge/2").is_dir()
            && !swarm_b.run.join("judge/2/work").exists()
    });
    assert!(!swarm_b.run.join("results/1/2.json").exists());
    std::fs::write(swarm_b.package.join("open-pre-1"), "").expect("open sub 1 failing preflight");
    let out_b = finished(child_b);
    assert!(
        out_b.status.success(),
        "{}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    assert_eq!(swarm_b.result("1", 1)["verdict"], "invalid");
    assert_eq!(swarm_b.result("1", 1)["failure_reason"], "preflight");
    assert_eq!(swarm_b.result("1", 2)["verdict"], "valid");
    assert!(
        swarm_b.events_named("recheck").is_empty(),
        "sub 2 must commit clean without recheck when sub 1 fails preflight"
    );
    let result_order_b: Vec<u64> = swarm_b
        .events_named("result")
        .iter()
        .map(|event| event["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(result_order_b, vec![1, 2]);
    assert_judge_dir_empty(&swarm_b);

    let preflight_c = r#"if [ "$(cat answer)" = "bad-during-recheck" ]; then
  echo '{"valid":false,"notes":"fast fail while recheck active"}'
  exit 1
fi
exit 0"#;
    let judge_c = r#"v=$(cat answer)
if [ "$v" = "g1" ]; then
  touch "$PACKAGE/c-started-1"
  until [ -e "$PACKAGE/c-open-1" ]; do sleep 0.02; done
  echo '{"valid":true,"measure":10,"notes":"sub1"}'
elif [ "$v" = "g2" ]; then
  touch "$PACKAGE/c-started-2"
  until [ -e "$PACKAGE/c-open-2" ]; do sleep 0.02; done
  echo '{"valid":true,"measure":20,"notes":"sub2"}'
else
  echo '{"valid":false,"failure_reason":"preflight","notes":"spoofed"}'
fi"#;
    let recheck_c = r#"touch "$PACKAGE/c-recheck-started-$SMENOS_SUBMISSION"
until [ -e "$PACKAGE/c-recheck-open-$SMENOS_SUBMISSION" ]; do sleep 0.02; done
cat "$SMENOS_JUDGMENT""#;
    let swarm_c = Swarm::new(&[r#"
echo g1 > answer; submit answer > /dev/null
await test -e "$PACKAGE/c-started-1"
echo g2 > answer; submit answer > /dev/null
await test -e "$PACKAGE/c-recheck-started-2"
echo bad-during-recheck > answer; submit answer > /dev/null
await judged 3
touch "$PACKAGE/c-recheck-open-2"
echo spoof > answer; submit answer > /dev/null
await judged 4
exit 1"#])
    .with("judge_concurrency", json!(2))
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_c,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_c,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
        "recheck": {
            "command": recheck_c,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    let child_c = swarm_c.spawn();
    wait_for("c sub 1 and sub 2 started", || {
        swarm_c.package.join("c-started-1").exists() && swarm_c.package.join("c-started-2").exists()
    });
    std::fs::write(swarm_c.package.join("c-open-2"), "").expect("open c2");
    wait_for("c sub 2 buffered in ready", || {
        !swarm_c.run.join("judge/2/work").exists()
    });
    std::fs::write(swarm_c.package.join("c-open-1"), "").expect("open c1");
    let out_c = finished(child_c);
    assert!(
        out_c.status.success(),
        "{}",
        String::from_utf8_lossy(&out_c.stderr)
    );
    assert_eq!(swarm_c.result("1", 1)["verdict"], "valid");
    assert_eq!(swarm_c.result("1", 2)["verdict"], "valid");
    assert_eq!(swarm_c.result("1", 3)["verdict"], "invalid");
    assert_eq!(swarm_c.result("1", 3)["failure_reason"], "preflight");
    assert_eq!(
        swarm_c.result("1", 3)["notes"],
        "fast fail while recheck active"
    );
    assert_eq!(swarm_c.result("1", 4)["verdict"], "invalid");
    assert_eq!(swarm_c.result("1", 4)["failure_reason"], "judge_error");
    let result_order_c: Vec<u64> = swarm_c
        .events_named("result")
        .iter()
        .map(|event| event["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(result_order_c, vec![1, 3, 2, 4]);
    assert_judge_dir_empty(&swarm_c);
}

#[test]
fn judge_preflight_auto_replace_status_reconciliation_and_drain() {
    let preflight_auto = r#"v=$(cat answer)
if [ "$v" = "gate-pre" ]; then
  touch "$PACKAGE/pre-started-$SMENOS_SUBMISSION"
  until [ -e "$PACKAGE/open-pre-$SMENOS_SUBMISSION" ]; do sleep 0.02; done
fi
touch "$PACKAGE/pre-done-$SMENOS_SUBMISSION"
exit 0"#;
    let judge_auto = r#"printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/llm_log"
v=$(cat answer)
if [ "$v" = "hold-llm" ]; then
  touch "$PACKAGE/llm-started-$SMENOS_SUBMISSION"
  until [ -e "$PACKAGE/open-llm-$SMENOS_SUBMISSION" ]; do sleep 0.02; done
  echo '{"valid":true,"measure":10,"notes":"held"}'
else
  echo "{\"valid\":true,\"measure\":$v,\"notes\":\"ok\"}"
fi"#;

    let auto_swarm = Swarm::new(&[r#"
echo hold-llm > answer; submit answer > /dev/null
await test -e "$PACKAGE/llm-started-1"
echo 20 > answer; submit answer > /dev/null
await test -e "$PACKAGE/pre-done-2"
await test ! -d "$SMENOS_RUN/judge/preflight-2"
echo 5 > answer; submit answer > /dev/null
await test -e "$PACKAGE/pre-done-3"
touch "$PACKAGE/open-llm-1"
await judged 3
exit 1"#])
    .with("judge_concurrency", json!(1))
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_auto,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_auto,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    auto_swarm.ended("agents_ended");
    assert_eq!(auto_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(auto_swarm.result("1", 2)["verdict"], "retracted");
    assert_eq!(auto_swarm.result("1", 2)["replaced_by"], 3);
    assert_eq!(auto_swarm.result("1", 3)["verdict"], "valid");
    assert_eq!(auto_swarm.result("1", 3)["measure"], 5.0);
    assert_eq!(read(&auto_swarm.package.join("llm_log")), "1\n3\n");
    assert_judge_dir_empty(&auto_swarm);

    let preflight_drain = r#"if [ "$SMENOS_SUBMISSION" != "1" ] && [ ! -e "$PACKAGE/open-drain-pre" ]; then
  until [ -e "$PACKAGE/open-drain-pre" ]; do sleep 0.02; done
fi
v=$(cat answer)
if [ "$v" = "bad" ]; then
  echo '{"valid":false,"notes":"bad preflight in drain"}'
  exit 1
fi
exit 0"#;
    let judge_drain = r#"if [ -e "$PACKAGE/limit" ]; then
  until [ -e "$PACKAGE/all-5-submitted" ]; do sleep 0.02; done
  echo "quota exhausted" >&2
  exit 3
fi
printf '%s\n' "$SMENOS_SUBMISSION" >> "$PACKAGE/drain_llm_log"
echo "{\"valid\":true,\"measure\":$(cat answer),\"notes\":\"ok\"}""#;

    let drain_swarm = Swarm::new(&[
        r#"echo 11 > answer; submit answer > /dev/null; touch "$PACKAGE/dsub-1"; idle"#,
        r#"await test -e "$PACKAGE/dsub-1"; echo bad > answer; submit answer > /dev/null; touch "$PACKAGE/dsub-2"; idle"#,
        r#"await test -e "$PACKAGE/dsub-2"; echo 22 > answer; submit answer > /dev/null; touch "$PACKAGE/dsub-3"; idle"#,
        r#"await test -e "$PACKAGE/dsub-3"; echo bad > answer; submit answer > /dev/null; touch "$PACKAGE/dsub-4"; idle"#,
        r#"await test -e "$PACKAGE/dsub-4"; echo 33 > answer; submit answer > /dev/null; touch "$PACKAGE/all-5-submitted"; idle"#,
    ])
    .with("judge_concurrency", json!(1))
    .judge_json(json!({
        "sandbox": "none",
        "command": judge_drain,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "preflight": {
            "command": preflight_drain,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(drain_swarm.package.join("limit"), "").expect("arm usage limit");
    drain_swarm.ended("judge_usage_limit");
    std::fs::remove_file(drain_swarm.package.join("limit")).expect("clear usage limit");
    std::fs::write(drain_swarm.package.join("open-drain-pre"), "").expect("open drain preflight");

    let drain1 = drain_swarm
        .command("drain")
        .args(["--max-submissions", "2"])
        .stdin(Stdio::null())
        .output()
        .expect("bounded drain");
    assert!(
        drain1.status.success(),
        "{}",
        String::from_utf8_lossy(&drain1.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain1.stdout),
        "smenos: the run ended: drain_limit\n"
    );
    assert_eq!(drain_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(drain_swarm.result("2", 2)["verdict"], "invalid");
    assert_eq!(drain_swarm.result("2", 2)["failure_reason"], "preflight");
    assert_eq!(read(&drain_swarm.package.join("drain_llm_log")), "1\n");
    let status_mid = drain_swarm.status();
    assert!(
        status_mid.contains("\nsubmissions\t2 (3 pending; preflight=1)\n"),
        "expected reconciled status (2 settled, 3 pending, preflight=1): {status_mid}"
    );

    let drain2 = drain_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("full drain");
    assert!(
        drain2.status.success(),
        "{}",
        String::from_utf8_lossy(&drain2.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&drain2.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(drain_swarm.result("3", 3)["verdict"], "valid");
    assert_eq!(drain_swarm.result("4", 4)["verdict"], "invalid");
    assert_eq!(drain_swarm.result("4", 4)["failure_reason"], "preflight");
    assert_eq!(drain_swarm.result("5", 5)["verdict"], "valid");
    let drain_llm_log = read(&drain_swarm.package.join("drain_llm_log"));
    let drain_llm_lines: Vec<&str> = drain_llm_log.lines().collect();
    assert_eq!(drain_llm_lines.len(), 3, "{drain_llm_lines:?}");
    assert_eq!(drain_llm_lines[0], "1");
    let mut second_drain_lines = drain_llm_lines[1..].to_vec();
    second_drain_lines.sort_unstable();
    assert_eq!(second_drain_lines, ["3", "5"]);
    let status_after = drain_swarm.status();
    assert!(
        status_after.contains("\nsubmissions\t5 (preflight=2)\n"),
        "{status_after}"
    );
    assert_judge_dir_empty(&drain_swarm);

    let sigterm_pre = r#"v=$(cat answer)
if [ -e "$PACKAGE/arm-gates" ]; then
  if [ "$v" = "slow-pre" ]; then
    touch "$PACKAGE/sig-pre-1-started"
    until [ -e "$PACKAGE/sig-pre-1-open" ]; do sleep 0.02; done
  elif [ "$v" = "third" ]; then
    until [ -e "$PACKAGE/sig-pre-3-open" ]; do sleep 0.02; done
  fi
fi
exit 0"#;
    let sigterm_judge = r#"if [ -e "$PACKAGE/limit" ]; then
  until [ -e "$PACKAGE/all-3-submitted" ]; do sleep 0.02; done
  echo "limit" >&2
  exit 3
fi
v=$(cat answer)
if [ -e "$PACKAGE/arm-gates" ] && [ "$v" = "hold-judge" ]; then
  touch "$PACKAGE/sig-judge-2-started"
  until [ -e "$PACKAGE/sig-judge-2-open" ]; do sleep 0.02; done
fi
echo "{\"valid\":true,\"measure\":$SMENOS_SUBMISSION,\"notes\":\"ok\"}""#;

    let sigterm_swarm = Swarm::new(&[
        r#"echo slow-pre > answer; submit answer > /dev/null; touch "$PACKAGE/ssub-1"; idle"#,
        r#"await test -e "$PACKAGE/ssub-1"; echo hold-judge > answer; submit answer > /dev/null; touch "$PACKAGE/ssub-2"; idle"#,
        r#"await test -e "$PACKAGE/ssub-2"; echo third > answer; submit answer > /dev/null; touch "$PACKAGE/all-3-submitted"; idle"#,
    ])
    .with("judge_concurrency", json!(1))
    .judge_json(json!({
        "sandbox": "none",
        "command": sigterm_judge,
        "objective": {"kind": "single-direction", "direction": "lower"},
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
        "preflight": {
            "command": sigterm_pre,
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
        "recheck": {
            "command": "cat \"$SMENOS_JUDGMENT\"",
            "time_limit_seconds": 30,
            "memory_bytes": 67108864,
        },
    }));
    std::fs::write(sigterm_swarm.package.join("limit"), "").expect("arm limit");
    sigterm_swarm.ended("judge_usage_limit");
    assert_eq!(sigterm_swarm.events_named("submission").len(), 3);
    std::fs::remove_file(sigterm_swarm.package.join("limit")).expect("clear limit");
    std::fs::write(sigterm_swarm.package.join("arm-gates"), "").expect("arm gates");

    let sigterm_swarm = sigterm_swarm.with("judge_concurrency", json!(2));
    let mut drain_child = sigterm_swarm.start("drain");
    wait_for(
        "sub 1 in preflight and sub 2 in judging during drain",
        || {
            sigterm_swarm.package.join("sig-pre-1-started").exists()
                && sigterm_swarm.package.join("sig-judge-2-started").exists()
        },
    );
    signal(&drain_child, "TERM");
    let _ = exited(&mut drain_child);
    wait_for("supervisor entered Ending phase after SIGTERM", || {
        let probe = sigterm_swarm
            .command("extend")
            .args(["--judge-concurrency", "2"])
            .output()
            .expect("probe extend");
        !probe.status.success() && String::from_utf8_lossy(&probe.stderr).contains("already ending")
    });
    std::fs::write(sigterm_swarm.package.join("sig-pre-1-open"), "").expect("open pre 1");
    std::fs::write(sigterm_swarm.package.join("sig-judge-2-open"), "").expect("open judge 2");
    std::fs::write(sigterm_swarm.package.join("sig-pre-3-open"), "").expect("open pre 3");
    wait_for("interrupted drain end event written", || {
        sigterm_swarm.events_named("end").len() == 2
    });
    assert_eq!(sigterm_swarm.last_end()["reason"], "interrupted");
    assert_eq!(sigterm_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(sigterm_swarm.result("2", 2)["verdict"], "valid");
    assert!(
        !sigterm_swarm.run.join("results/3/3.json").exists(),
        "sub 3 must remain unjudged after SIGTERM"
    );
    let sigterm_order: Vec<u64> = sigterm_swarm
        .events_named("result")
        .iter()
        .map(|event| event["number"].as_u64().expect("number"))
        .collect();
    assert_eq!(sigterm_order, vec![1, 2]);
    let sigterm_status = sigterm_swarm.status();
    assert!(
        sigterm_status.contains("\nsubmissions\t2 (1 pending)\n"),
        "{sigterm_status}"
    );
    assert_judge_dir_empty(&sigterm_swarm);

    std::fs::remove_file(sigterm_swarm.package.join("arm-gates")).expect("clear gates");
    let final_drain = sigterm_swarm
        .command("drain")
        .stdin(Stdio::null())
        .output()
        .expect("final drain");
    assert!(
        final_drain.status.success(),
        "{}",
        String::from_utf8_lossy(&final_drain.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&final_drain.stdout),
        "smenos: the run ended: drained\n"
    );
    assert_eq!(sigterm_swarm.result("3", 3)["verdict"], "valid");
    assert_judge_dir_empty(&sigterm_swarm);
}
