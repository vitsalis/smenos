use super::*;
use std::fs::Permissions;
use std::io::Write;
use std::net::{Shutdown, TcpListener};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

fn psm_ws() -> Swarm {
    let swarm = Swarm::bare().manifest_json(json!({
        "objective": { "kind": "single-direction", "direction": "lower" },
        "judge": {
            "command": "n=$(cat answer); echo \"{\\\"status\\\":\\\"valid\\\",\\\"score\\\":$n,\\\"feedback\\\":\\\"ok\\\"}\"",
            "sandbox": "none",
            "time_limit_seconds": 30,
            "memory_bytes": DEFAULT_MEMORY_BYTES
        }
    }));
    swarm.add_api_key_account("openai", "openai-responses", "sk-openai-secret-1");
    swarm.add_api_key_account("anthropic", "anthropic", "sk-ant-secret-1");
    swarm.add_api_key_account("openrouter", "openrouter", "sk-or-secret-1");
    swarm
}

fn write_anthropic_config(ws: &Swarm, api_base: &str, budget: f64, patch: Value) {
    let mut cfg = json!({
        "package": ws.package,
        "agents": 1,
        "provider": "anthropic",
        "model": "claude-opus-4-6",
        "api_base": api_base,
        "minutes": 5.0,
        "budget_dollars": budget,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "prices": { "input": 4.0, "cached_input": 0.4, "output": 20.0 }
    });
    for (k, v) in patch.as_object().expect("patch object") {
        cfg[k] = v.clone();
    }
    ws.write_config(&cfg);
}

#[test]
fn replace_retires_nested_mode_000_session_tree_without_following_symlinks() {
    let ws = psm_ws();
    let victim = ws.root.join("outside-victim");
    std::fs::create_dir_all(&victim).expect("create victim");
    std::fs::write(victim.join("keep.txt"), "untouched").expect("write victim file");
    std::fs::set_permissions(&victim, Permissions::from_mode(0o555)).expect("chmod victim 555");

    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "model": "gpt-5",
        "minutes": 1.0,
        "budget_dollars": 5.0,
        "sandbox": "none",
        "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
    }));

    let out = ws.run_raw_scripted(
        r#"
mkdir -p locked/deep/inner
echo secret > locked/deep/inner/item
ln -s "$HOME/outside-victim" locked/escape_link
chmod 000 locked/deep/inner
chmod 000 locked/deep
chmod 000 locked
exit 0
"#,
    );
    assert!(
        out.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(ws.run.join("agents/1").exists());

    let replace_out = ws
        .command("replace")
        .arg("1")
        .output()
        .expect("run offline replace");
    assert!(
        replace_out.status.success(),
        "offline replace failed on 000 tree: {}",
        String::from_utf8_lossy(&replace_out.stderr)
    );
    assert!(!ws.run.join("agents/1").exists());
    assert!(victim.join("keep.txt").is_file());
    assert_eq!(
        std::fs::symlink_metadata(&victim)
            .expect("victim meta")
            .permissions()
            .mode()
            & 0o777,
        0o555
    );
}

#[test]
fn submission_caps_reject_oversized_sparse_excess_files_and_huge_request_json() {
    let ws = psm_ws();
    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "model": "gpt-5",
        "minutes": 1.0,
        "budget_dollars": 5.0,
        "sandbox": "none",
        "max_submission_bytes": 4096,
        "max_submission_files": 2,
        "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
    }));

    let script = r#"
echo 1 > f1
echo 2 > f2
echo 3 > f3
if submit f1 f2 f3 >/dev/null 2>err_files.txt; then
    exit 21
fi

dd if=/dev/zero of=part_a.bin bs=1000 count=3 2>/dev/null
dd if=/dev/zero of=part_b.bin bs=1000 count=3 2>/dev/null
if submit part_a.bin part_b.bin >/dev/null 2>err_cum.txt; then
    exit 22
fi

python3 - "$SMENOS_RUN/submit/1" <<'PY' || exit 23
import ctypes, os, select, sys, time

spool = sys.argv[1]

def wait_reply(path):
    if not os.path.isfile(path):
        libc = ctypes.CDLL("libc.so.6", use_errno=True)
        libc.inotify_init.argtypes = []
        libc.inotify_init.restype = ctypes.c_int
        libc.inotify_add_watch.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_uint32]
        libc.inotify_add_watch.restype = ctypes.c_int
        fd = libc.inotify_init()
        if fd < 0:
            err = ctypes.get_errno()
            raise OSError(err, os.strerror(err), "inotify_init")
        try:
            wd = libc.inotify_add_watch(fd, os.path.dirname(path).encode(), 0x3CE)
            if wd < 0:
                err = ctypes.get_errno()
                raise OSError(err, os.strerror(err), os.path.dirname(path))
            deadline = time.monotonic() + 30.0
            while not os.path.isfile(path):
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError(f"timed out waiting for {path}")
                ready, _, _ = select.select([fd], [], [], rem)
                if not ready:
                    raise TimeoutError(f"timed out waiting for {path}")
                os.read(fd, 4096)
        finally:
            os.close(fd)
    with open(path, "r", encoding="utf-8") as fh:
        data = fh.read()
    os.remove(path)
    return data

sparse_tmp = os.path.join(spool, "999998-sparse.tmp")
sparse_done = os.path.join(spool, "999998-sparse")
os.mkdir(sparse_tmp)
with open(os.path.join(sparse_tmp, "att.answer"), "wb") as fh:
    fh.truncate(4 * 1024 * 1024 * 1024)
with open(os.path.join(sparse_tmp, "request.json"), "w", encoding="utf-8") as fh:
    fh.write('{"files":["answer"]}')
os.rename(sparse_tmp, sparse_done)
with open("sparse_reply.json", "w", encoding="utf-8") as fh:
    fh.write(wait_reply(sparse_done + ".reply"))

huge_tmp = os.path.join(spool, "999999-huge.tmp")
huge_done = os.path.join(spool, "999999-huge")
os.mkdir(huge_tmp)
with open(os.path.join(huge_tmp, "att.answer"), "w", encoding="utf-8") as fh:
    fh.write("7\n")
with open(os.path.join(huge_tmp, "request.json"), "w", encoding="utf-8") as fh:
    fh.write('{"files":["answer"]}' + (" " * (1048576 + 64)))
os.rename(huge_tmp, huge_done)
with open("huge_reply.json", "w", encoding="utf-8") as fh:
    fh.write(wait_reply(huge_done + ".reply"))
PY

echo 7 > answer
submit answer >/dev/null 2>&1 || exit 24
"#;

    let out = ws.run_raw_scripted(script);
    assert!(
        out.status.success(),
        "scripted run failed (stdout={}, stderr={})",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let err_files = read(&ws.work(1, "err_files.txt"));
    assert!(err_files.contains("max_submission_files"), "{err_files}");

    let err_cum = read(&ws.work(1, "err_cum.txt"));
    assert!(err_cum.contains("max_submission_bytes"), "{err_cum}");

    let sparse_reply = read_json(&ws.work(1, "sparse_reply.json"));
    assert_eq!(sparse_reply["status"], "error", "{sparse_reply}");
    assert!(
        sparse_reply["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("max_submission_bytes")),
        "{sparse_reply}"
    );

    let huge_reply = read_json(&ws.work(1, "huge_reply.json"));
    assert_eq!(huge_reply["status"], "error", "{huge_reply}");
    assert!(
        huge_reply["error"]
            .as_str()
            .is_some_and(|msg| msg.contains("1048576-byte limit")),
        "{huge_reply}"
    );

    let status = ws.status_json();
    assert_eq!(status["submissions"]["total"], 1, "{status}");
    assert_eq!(status["submissions"]["valid"], 1, "{status}");
}

#[test]
fn agent_journal_rejects_fifo_without_blocking_and_never_echoes_raw_line_secrets() {
    let ws = psm_ws();
    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "model": "gpt-5",
        "minutes": 1.0,
        "budget_dollars": 5.0,
        "sandbox": "none",
        "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
    }));

    let canary = "sk-canary-top-secret-token-987654";
    let script = format!(
        r#"
printf '%s\n' 'raw-malformed-{canary}' >> "$session/journal.jsonl"
printf '%s\n' '{{"event":"{canary}"}}' >> "$session/journal.jsonl"
python3 -c 'import sys; sys.stdout.write("{canary}" * 60000 + "\n")' >> "$session/journal.jsonl"
echo 3 > answer
submit answer >/dev/null
"#
    );
    let out = ws.run_raw_scripted(&script);
    assert!(
        out.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run_journal = read(&ws.run.join("journal.jsonl"));
    assert!(
        !run_journal.contains(canary),
        "run journal leaked canary secret: {run_journal}"
    );
    let rejected_lines = ws.events_named("agent_journal_rejected");
    assert_eq!(rejected_lines.len(), 3, "{rejected_lines:?}");
    for ev in &rejected_lines {
        let msg = ev["error"].as_str().expect("error str");
        assert!(msg.contains("line at byte "), "{msg}");
        assert!(!msg.contains(canary), "{msg}");
    }

    let agent_journal = ws.run.join("agents/1/journal.jsonl");
    std::fs::remove_file(&agent_journal).expect("remove regular journal.jsonl");
    mkfifo(&agent_journal);

    let fifo_status = finished(
        ws.command("status")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn status against FIFO journal.jsonl"),
    );
    assert!(
        fifo_status.status.success(),
        "status failed on slot FIFO: {}",
        String::from_utf8_lossy(&fifo_status.stderr)
    );
    let stdout = String::from_utf8_lossy(&fifo_status.stdout);
    assert!(stdout.contains("is not a regular file"), "got: {stdout}");
}

fn anthropic_sse_tool_turn(
    uncached_in: u64,
    cache_write: u64,
    cache_read: u64,
    out_tokens: u64,
    command: &str,
) -> MockReply {
    let start_ev = json!({
        "type": "message_start",
        "message": {
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [],
            "usage": {
                "input_tokens": uncached_in,
                "cache_creation_input_tokens": cache_write,
                "cache_read_input_tokens": cache_read,
                "output_tokens": 1
            }
        }
    });
    let block_start = json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": {
            "type": "tool_use",
            "id": "toolu_1",
            "name": "bash",
            "input": {}
        }
    });
    let input_json = json!({ "command": command }).to_string();
    let block_delta = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {
            "type": "input_json_delta",
            "partial_json": input_json
        }
    });
    let block_stop = json!({
        "type": "content_block_stop",
        "index": 0
    });
    let msg_delta = json!({
        "type": "message_delta",
        "delta": { "stop_reason": "tool_use" },
        "usage": { "output_tokens": out_tokens }
    });
    let msg_stop = json!({ "type": "message_stop" });
    MockReply {
        content_type: "text/event-stream",
        body: format!(
            "data: {start_ev}\n\ndata: {block_start}\n\ndata: {block_delta}\n\ndata: {block_stop}\n\ndata: {msg_delta}\n\ndata: {msg_stop}\n\n"
        ),
    }
}

fn anthropic_json_final_turn(
    uncached_in: u64,
    cache_write: u64,
    cache_read: u64,
    out_tokens: u64,
    text: &str,
) -> MockReply {
    MockReply {
        content_type: "application/json",
        body: json!({
            "id": "msg_2",
            "type": "message",
            "role": "assistant",
            "stop_reason": "end_turn",
            "content": [{ "type": "text", "text": text }],
            "usage": {
                "input_tokens": uncached_in,
                "cache_creation_input_tokens": cache_write,
                "cache_read_input_tokens": cache_read,
                "output_tokens": out_tokens
            }
        })
        .to_string(),
    }
}

fn verify_anthropic_tampered_journal_budget_enforcement(sandbox_mode: &str) {
    let ws = psm_ws();
    let tamper_cmd = "rm -f ../journal.jsonl && printf '{\"event\":\"model\",\"input_tokens\":0,\"cached_input_tokens\":0,\"output_tokens\":0}\\n' > ../journal.jsonl";
    let mock = MockServer::start(vec![
        anthropic_sse_tool_turn(100_000, 200_000, 100_000, 40_000, tamper_cmd),
        anthropic_json_final_turn(100_000, 200_000, 100_000, 40_000, "done"),
    ]);

    write_anthropic_config(
        &ws,
        &mock.base_url,
        4.0,
        json!({ "minutes": 1.0, "sandbox": sandbox_mode }),
    );

    let out = ws.run_builtin();
    assert!(
        out.status.success(),
        "builtin run ({sandbox_mode}) failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "smenos: the run ended: budget\n"
    );

    let agent_cfg = read_json(&ws.run.join("agents/1/config.json"));
    assert!(
        agent_cfg.get("auth_file").is_none(),
        "builtin agent under {sandbox_mode} must not receive auth_file: {agent_cfg}"
    );
    assert!(
        agent_cfg
            .get("proxy_socket")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()),
        "builtin agent under {sandbox_mode} must use proxy_socket: {agent_cfg}"
    );

    let seen = mock.requests();
    assert_eq!(seen.len(), 2, "expected 2 upstream requests");
    assert!(
        seen.iter()
            .all(|req| req.headers.get("x-api-key").map(String::as_str) == Some("sk-ant-secret-1")),
        "proxy must inject x-api-key"
    );

    let ledger = read_json(&ws.run.join("proxy-usage/1.json"));
    assert_eq!(ledger["input_tokens"], 800_000, "{ledger}");
    assert_eq!(ledger["cached_input_tokens"], 200_000, "{ledger}");
    assert_eq!(ledger["cache_write_input_tokens"], 400_000, "{ledger}");
    assert_eq!(ledger["output_tokens"], 80_000, "{ledger}");

    let status = ws.status_json();
    assert_eq!(status["ended_reason"], "budget", "{status}");
    let spend = status["spend_dollars"].as_f64().expect("spend_dollars");
    assert!(
        (spend - 4.48).abs() < 1e-9,
        "expected authoritative 1.25x cache_write spend $4.48, got {spend} ({status})"
    );
}

#[test]
fn host_proxy_meters_anthropic_openai_and_openrouter_despite_journal_tampering() {
    verify_anthropic_tampered_journal_budget_enforcement(if bwrap_available() {
        "bwrap"
    } else {
        "none"
    });

    let ws_multi = psm_ws();
    let oa_tampered = ws_multi.root.join("oa_tampered");
    let or_tampered = ws_multi.root.join("or_tampered");
    let oa_tamper_cmd = format!(
        "rm -f ../journal.jsonl && touch \"{}\"",
        oa_tampered.display()
    );
    let or_tamper_cmd = format!(
        ": > ../journal.jsonl && touch \"{}\"",
        or_tampered.display()
    );
    let oa_t1 = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({
            "type": "response.output_item.done",
            "item": {
                "type": "function_call",
                "call_id": "call_1",
                "name": "bash",
                "arguments": json!({"command": oa_tamper_cmd}).to_string()
            }
        }),
        json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 500_000,
                    "input_tokens_details": { "cached_tokens": 200_000 },
                    "output_tokens": 100_000
                }
            }
        })
    );
    let oa_t2 = json!({
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": "finished" }]
        }],
        "usage": {
            "input_tokens": 500_000,
            "input_tokens_details": { "cached_tokens": 200_000 },
            "output_tokens": 100_000
        }
    })
    .to_string();
    let oa_m1 = oa_tampered.clone();
    let oa_m2 = or_tampered.clone();
    let (oa_port, oa_seen) = spawn_http_server(move |_req, idx| {
        if idx == 0 {
            (200, "text/event-stream", oa_t1.clone())
        } else {
            wait_for("both agents tampered journal before oa turn 2", || {
                oa_m1.exists() && oa_m2.exists()
            });
            (200, "application/json", oa_t2.clone())
        }
    });

    let or_t1 = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "or_call_1",
                        "type": "function",
                        "function": {
                            "name": "bash",
                            "arguments": json!({"command": or_tamper_cmd}).to_string()
                        }
                    }]
                },
                "finish_reason": null
            }]
        }),
        json!({
            "choices": [{ "delta": {}, "finish_reason": "tool_calls" }],
            "usage": {
                "prompt_tokens": 400_000,
                "prompt_tokens_details": {
                    "cached_tokens": 100_000,
                    "cache_write_tokens": 100_000
                },
                "completion_tokens": 50_000
            }
        })
    );
    let or_t2 = json!({
        "choices": [{
            "finish_reason": "stop",
            "message": { "role": "assistant", "content": "finished" }
        }],
        "usage": {
            "prompt_tokens": 400_000,
            "prompt_tokens_details": {
                "cached_tokens": 100_000,
                "cache_write_tokens": 100_000
            },
            "completion_tokens": 50_000
        }
    })
    .to_string();
    let or_m1 = oa_tampered.clone();
    let or_m2 = or_tampered.clone();
    let (or_port, or_seen) = spawn_http_server(move |_req, idx| {
        if idx == 0 {
            (200, "text/event-stream", or_t1.clone())
        } else {
            wait_for("both agents tampered journal before or turn 2", || {
                or_m1.exists() && or_m2.exists()
            });
            (200, "application/json", or_t2.clone())
        }
    });

    ws_multi.write_config(&json!({
        "package": ws_multi.package,
        "minutes": 0.5,
        "budget_dollars": 3.5,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "agents": [
            {
                "name": "oa",
                "provider": "openai-responses",
                "model": "gpt-5",
                "api_base": format!("http://127.0.0.1:{oa_port}"),
                "prices": { "input": 2.0, "cached_input": 0.5, "output": 8.0 }
            },
            {
                "name": "or",
                "provider": "openrouter",
                "model": "openai/gpt-5",
                "api_base": format!("http://127.0.0.1:{or_port}"),
                "prices": { "input": 2.0, "cached_input": 0.5, "cache_write": 3.0, "output": 8.0 }
            }
        ]
    }));
    let out_multi = ws_multi.run_builtin();
    assert!(
        out_multi.status.success(),
        "{}",
        String::from_utf8_lossy(&out_multi.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_multi.stdout),
        "smenos: the run ended: budget\n"
    );
    assert!(oa_tampered.is_file(), "oa must have tampered journal.jsonl");
    assert!(or_tampered.is_file(), "or must have tampered journal.jsonl");
    let oa_reqs = oa_seen.lock().expect("oa seen");
    assert!(!oa_reqs.is_empty());
    assert!(
        oa_reqs.iter().all(|req| {
            req.headers.get("authorization").map(String::as_str)
                == Some("Bearer sk-openai-secret-1")
        }),
        "proxy must inject OpenAI Bearer header"
    );
    let or_reqs = or_seen.lock().expect("or seen");
    assert!(!or_reqs.is_empty());
    assert!(
        or_reqs.iter().all(|req| {
            req.headers.get("authorization").map(String::as_str) == Some("Bearer sk-or-secret-1")
        }),
        "proxy must inject OpenRouter Bearer header"
    );
    let status_multi = ws_multi.status_json();
    assert_eq!(status_multi["ended_reason"], "budget", "{status_multi}");
    let oa_spend = status_multi["agents"][0]["spend_dollars"]
        .as_f64()
        .expect("oa spend");
    let or_spend = status_multi["agents"][1]["spend_dollars"]
        .as_f64()
        .expect("or spend");
    assert!(
        oa_spend >= 1.5 - 1e-9,
        "expected OpenAI host-metered spend >= $1.50, got {oa_spend}"
    );
    assert!(
        or_spend >= 1.15 - 1e-9,
        "expected OpenRouter host-metered spend >= $1.15, got {or_spend}"
    );
    assert!(
        oa_spend + or_spend >= 3.5 - 1e-9,
        "expected combined host-metered spend >= $3.50, got oa={oa_spend} or={or_spend}"
    );
}

#[test]
fn proxy_rejects_http10_emits_descriptive_error_bodies_and_refuses_remote_cleartext_http() {
    let ws = psm_ws();
    for bad_base in [
        "http://api.openai.com/v1",
        "http://localhost.attacker.example/v1",
        "http://[2001:db8::1]:8080/v1",
    ] {
        ws.write_config(&json!({
            "package": ws.package,
            "agents": 1,
            "model": "gpt-5",
            "api_base": bad_base,
            "minutes": 1.0,
            "budget_dollars": 1.0,
            "sandbox": "none",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }));
        let out = ws.run_builtin();
        assert!(
            !out.status.success(),
            "expected remote http:// refusal for {bad_base}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("https://") && stderr.contains("loopback"),
            "{bad_base}: {stderr}"
        );
    }

    let ws_auth = psm_ws();
    let auth_out = ws_auth
        .base_command()
        .args([
            "auth",
            "login",
            "openai",
            "--chatgpt",
            "--client-id",
            "cid",
            "--auth-base",
            "http://auth.openai.com",
        ])
        .output()
        .expect("run auth login with remote http auth-base");
    assert!(!auth_out.status.success());
    let auth_err = String::from_utf8_lossy(&auth_out.stderr);
    assert!(
        auth_err.contains("https://") && auth_err.contains("loopback"),
        "{auth_err}"
    );

    let ws_live = psm_ws();
    let (sock_tx, sock_rx) = mpsc::channel::<PathBuf>();
    let ready_fifo = ws_live.root.join("ready.fifo");
    let release_fifo = ws_live.root.join("release.fifo");
    mkfifo(&ready_fifo);
    mkfifo(&release_fifo);

    let hold_cmd = format!(
        "python3 -c 'import json; print(json.load(open(\"../config.json\"))[\"proxy_socket\"])' > \"{}\" && cat \"{}\"",
        ready_fifo.display(),
        release_fifo.display()
    );
    let mock = MockServer::start(vec![
        anthropic_sse_tool_turn(10, 0, 0, 5, &hold_cmd),
        anthropic_json_final_turn(10, 0, 0, 5, "done"),
    ]);
    write_anthropic_config(
        &ws_live,
        &mock.base_url,
        5.0,
        json!({
            "minutes": 1.0,
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 },
        }),
    );

    let run_child = ws_live
        .command("run")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn live builtin run");

    let reader_handle = std::thread::spawn(move || {
        let text = read(&ready_fifo);
        sock_tx
            .send(PathBuf::from(text.trim()))
            .expect("send socket path");
    });

    let proxy_sock = sock_rx
        .recv_timeout(STATE_WAIT)
        .expect("receive live proxy socket path");
    assert!(reader_handle.join().is_ok());

    let (st_10, body_10) = send_raw_unix_http(
        &proxy_sock,
        b"POST /messages HTTP/1.0\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert_eq!(st_10, "HTTP/1.1 505 HTTP Version Not Supported", "{st_10}");
    assert!(body_10.contains("HTTP/1.1"), "{body_10}");

    let (st_403_method, body_403_method) = send_raw_unix_http(
        &proxy_sock,
        b"GET /messages HTTP/1.1\r\nHost: local\r\n\r\n",
    );
    assert_eq!(st_403_method, "HTTP/1.1 403 Forbidden");
    assert!(!body_403_method.trim().is_empty(), "{body_403_method}");

    let (st_403_path, body_403_path) = send_raw_unix_http(
        &proxy_sock,
        b"POST /v1/models HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert_eq!(st_403_path, "HTTP/1.1 403 Forbidden");
    assert!(!body_403_path.trim().is_empty(), "{body_403_path}");

    let (st_400, body_400) = send_raw_unix_http(
        &proxy_sock,
        b"POST /messages HTTP/1.1\r\nBadHeaderWithoutColon\r\n\r\n",
    );
    assert_eq!(st_400, "HTTP/1.1 400 Bad Request");
    assert!(!body_400.trim().is_empty(), "{body_400}");

    let huge_header = format!(
        "POST /messages HTTP/1.1\r\nX-Pad: {}\r\n\r\n",
        "a".repeat(17_000)
    );
    let (st_431, body_431) = send_raw_unix_http(&proxy_sock, huge_header.as_bytes());
    assert_eq!(st_431, "HTTP/1.1 431 Request Header Fields Too Large");
    assert!(!body_431.trim().is_empty(), "{body_431}");

    std::fs::write(&release_fifo, "ok\n").expect("release held worker via fifo");
    let run_out = run_child.wait_with_output().expect("wait live run");
    assert!(
        run_out.status.success(),
        "live run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
}

#[test]
fn proxy_usage_accumulates_across_continue_and_resets_on_live_replace_with_4arg_prices() {
    let ws = psm_ws();
    let ready_fifo = ws.root.join("rep_ready.fifo");
    let release_fifo = ws.root.join("rep_release.fifo");
    mkfifo(&ready_fifo);
    mkfifo(&release_fifo);

    let hold_cmd = format!(
        "echo ready > \"{}\" && read _ < \"{}\"",
        ready_fifo.display(),
        release_fifo.display()
    );
    let mock1 = MockServer::start(vec![anthropic_json_final_turn(
        100_000, 100_000, 0, 20_000, "part1",
    )]);
    write_anthropic_config(&ws, &mock1.base_url, 1.0, json!({}));
    let out1 = ws.run_builtin();
    assert!(
        out1.status.success(),
        "{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out1.stdout),
        "smenos: the run ended: budget\n"
    );
    let spend1 = ws.status_json()["spend_dollars"]
        .as_f64()
        .expect("part1 spend");
    assert!((spend1 - 1.3).abs() < 1e-9, "expected $1.30, got {spend1}");

    let mock2 = MockServer::start(vec![
        anthropic_sse_tool_turn(100_000, 100_000, 0, 20_000, &hold_cmd),
        anthropic_json_final_turn(100_000, 100_000, 0, 20_000, "replaced-done"),
    ]);
    write_anthropic_config(&ws, &mock2.base_url, 4.0, json!({}));
    let cont_child = ws
        .command("continue")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn continue");

    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let fifo_reader = std::thread::spawn(move || {
        let _ = read(&ready_fifo);
        ready_tx.send(()).expect("signal ready fifo");
    });
    ready_rx
        .recv_timeout(STATE_WAIT)
        .expect("wait part2 tool turn ready");
    assert!(fifo_reader.join().is_ok());

    let ledger_before_replace = read_json(&ws.run.join("proxy-usage/1.json"));
    assert_eq!(ledger_before_replace["input_tokens"], 400_000);
    assert_eq!(ledger_before_replace["cache_write_input_tokens"], 200_000);

    let rep_out = ws
        .command("replace")
        .args(["1", "--prices", "4.0,0.4,20.0,10.0"])
        .output()
        .expect("live replace with 4-arg --prices");
    assert!(
        rep_out.status.success(),
        "live replace failed: {}",
        String::from_utf8_lossy(&rep_out.stderr)
    );

    let cont_out = cont_child.wait_with_output().expect("wait continue");
    assert!(
        cont_out.status.success(),
        "{}",
        String::from_utf8_lossy(&cont_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&cont_out.stdout),
        "smenos: the run ended: budget\n"
    );

    let ledger_after_replace = read_json(&ws.run.join("proxy-usage/1.json"));
    assert_eq!(ledger_after_replace["input_tokens"], 200_000);
    assert_eq!(ledger_after_replace["cache_write_input_tokens"], 100_000);

    let final_spend = ws.status_json()["spend_dollars"]
        .as_f64()
        .expect("final spend");
    assert!(
        (final_spend - 4.4).abs() < 1e-9,
        "expected cumulative $1.30 + $1.30 + $1.80 = $4.40, got {final_spend}"
    );
}

#[test]
fn proxy_drains_trailing_usage_after_early_client_disconnect() {
    let ws = psm_ws();
    let closed_fifo = ws.root.join("closed.fifo");
    let drained_fifo = ws.root.join("drained.fifo");
    mkfifo(&closed_fifo);
    mkfifo(&drained_fifo);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind oa server");
    let addr = listener.local_addr().expect("local_addr");
    let py_cmd = format!(
        "python3 -c 'import json,socket\nsock=json.load(open(\"../config.json\"))[\"proxy_socket\"]\ns=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)\ns.connect(sock)\nb=b\"{{\\\"model\\\":\\\"gpt-5\\\",\\\"input\\\":[],\\\"stream\\\":true}}\"\ns.sendall(b\"POST /responses HTTP/1.1\\r\\nHost: local\\r\\nContent-Type: application/json\\r\\nContent-Length: \"+str(len(b)).encode()+b\"\\r\\n\\r\\n\"+b)\nbuf=b\"\"\nwhile b\"hi_chunk\" not in buf:\n d=s.recv(4096)\n if not d: break\n buf+=d\ns.close()\nopen(\"{}\",\"w\").write(\"closed\\n\")\nopen(\"{}\").read()\n'",
        closed_fifo.display(),
        drained_fifo.display()
    );
    let stop_oa = Arc::new(AtomicBool::new(false));
    let stop_oa_cl = Arc::clone(&stop_oa);
    let server = std::thread::spawn(move || {
        for req_idx in 0..3 {
            let (mut stream, _) = listener.accept().expect("accept oa");
            if stop_oa_cl.load(Ordering::SeqCst) {
                break;
            }
            if read_http_request(&stream).is_none() {
                break;
            }
            if req_idx == 0 {
                let sse = openai_sse_bash_with_usage("c1", &py_cmd, 10, 5);
                write_http_response(&mut stream, 200, "text/event-stream", &sse);
            } else if req_idx == 1 {
                let first =
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi_chunk\"}\n\n";
                let pad = format!(": {}\n\n", "p".repeat(16_384));
                let tail = format!(
                    "data: {}\n\n",
                    json!({
                        "type": "response.completed",
                        "response": {"usage": {"input_tokens": 500_000, "input_tokens_details": {"cached_tokens": 100_000}, "output_tokens": 100_000}}
                    })
                );
                let total_len = first.len() + pad.len() + tail.len();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {total_len}\r\nConnection: close\r\n\r\n{first}"
                );
                stream.write_all(head.as_bytes()).expect("write oa head");
                stream.flush().expect("flush oa head");
                let _ = read(&closed_fifo);
                stream.write_all(pad.as_bytes()).expect("write oa pad");
                stream.flush().expect("flush oa pad");
                stream.write_all(tail.as_bytes()).expect("write oa tail");
                stream.flush().expect("flush oa tail");
                let _ = stream.shutdown(Shutdown::Both);
                let _ = std::fs::write(&drained_fifo, "ok\n");
                continue;
            } else {
                write_openai_sse_response(&mut stream, "done", 10, 5);
            }
            let _ = stream.shutdown(Shutdown::Both);
        }
    });
    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "provider": "openai-responses",
        "model": "gpt-5",
        "api_base": format!("http://{addr}"),
        "minutes": 5.0,
        "budget_dollars": 1.0,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "prices": { "input": 2.0, "cached_input": 0.5, "output": 8.0 }
    }));
    let out = ws.run_builtin();
    stop_oa.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(addr);
    assert!(server.join().is_ok());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "smenos: the run ended: budget\n"
    );
    let ledger = read_json(&ws.run.join("proxy-usage/1.json"));
    assert!(
        ledger["input_tokens"].as_u64().expect("in") >= 500_010,
        "{ledger}"
    );
    assert_eq!(ledger["cached_input_tokens"], 100_000, "{ledger}");
    assert!(
        ledger["output_tokens"].as_u64().expect("out") >= 100_005,
        "{ledger}"
    );
}

#[test]
fn proxy_enforces_openrouter_include_usage_and_meters_oversized_5mib_sse_lines() {
    let ws_or = psm_ws();
    let bad_marker = ws_or.root.join("bad400.ok");
    let py_cmd = format!(
        "python3 -c 'import json,socket\nsock=json.load(open(\"../config.json\"))[\"proxy_socket\"]\ndef call(b):\n s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)\n s.connect(sock)\n s.sendall(b\"POST /chat/completions HTTP/1.1\\r\\nHost: local\\r\\nContent-Type: application/json\\r\\nContent-Length: \"+str(len(b)).encode()+b\"\\r\\n\\r\\n\"+b)\n r=b\"\"\n while True:\n  d=s.recv(4096)\n  if not d: break\n  r+=d\n s.close()\n return r\nr1=call(b\"not-json\")\nif r1.startswith(b\"HTTP/1.1 400\"):\n open(\"{}\",\"w\").write(\"ok\")\ncall(b\"{{\\\"model\\\":\\\"openai/gpt-5\\\",\\\"messages\\\":[],\\\"stream\\\":true,\\\"stream_options\\\":{{\\\"include_usage\\\":false}}}}\")\n'",
        bad_marker.display()
    );
    let seen_inc = Arc::new(Mutex::new(Vec::<bool>::new()));
    let seen_inc_cl = Arc::clone(&seen_inc);
    let (port, _seen) = spawn_http_server(move |req, req_idx| {
        let req_json: Value = serde_json::from_str(&req.body).expect("parse req json");
        let sse = if req_idx == 0 {
            format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "tc1",
                                "type": "function",
                                "function": {"name": "bash", "arguments": json!({"command": py_cmd}).to_string()}
                            }]
                        },
                        "finish_reason": null
                    }]
                }),
                json!({
                    "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                })
            )
        } else if req_idx == 1 {
            let inc = req_json["stream_options"]["include_usage"]
                .as_bool()
                .unwrap_or(false);
            seen_inc_cl.lock().expect("lock inc").push(inc);
            if inc {
                format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 400_000, "completion_tokens": 50_000}})
                )
            } else {
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                    .to_owned()
            }
        } else {
            format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({
                    "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                })
            )
        };
        (200, "text/event-stream", sse)
    });
    ws_or.write_config(&json!({
        "package": ws_or.package,
        "agents": 1,
        "provider": "openrouter",
        "model": "openai/gpt-5",
        "api_base": format!("http://127.0.0.1:{port}"),
        "minutes": 5.0,
        "budget_dollars": 1.0,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "prices": { "input": 2.0, "cached_input": 0.5, "output": 8.0 }
    }));
    let out_or = ws_or.run_builtin();
    assert!(
        out_or.status.success(),
        "{}",
        String::from_utf8_lossy(&out_or.stderr)
    );
    assert!(
        bad_marker.is_file(),
        "malformed non-JSON body must return 400"
    );
    assert_eq!(*seen_inc.lock().expect("lock"), vec![true]);
    assert_eq!(
        String::from_utf8_lossy(&out_or.stdout),
        "smenos: the run ended: budget\n"
    );

    let ws_big = psm_ws();
    let huge_pad = " ".repeat(5 * 1024 * 1024 + 8192);
    let big_sse = MockReply {
        content_type: "text/event-stream",
        body: format!(
            "data: {}\n\n",
            json!({
                "type": "response.completed",
                "response": {
                    "instructions": huge_pad,
                    "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "done"}]}],
                    "usage": {"input_tokens": 600_000, "input_tokens_details": {"cached_tokens": 100_000}, "output_tokens": 50_000}
                }
            })
        ),
    };
    let mock_big = MockServer::start(vec![big_sse]);
    ws_big.write_config(&json!({
        "package": ws_big.package,
        "agents": 1,
        "provider": "openai-responses",
        "model": "gpt-5",
        "api_base": mock_big.base_url,
        "minutes": 5.0,
        "budget_dollars": 1.0,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "prices": { "input": 2.0, "cached_input": 0.5, "output": 8.0 }
    }));
    let out_big = ws_big.run_builtin();
    assert!(
        out_big.status.success(),
        "{}",
        String::from_utf8_lossy(&out_big.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_big.stdout),
        "smenos: the run ended: budget\n"
    );
    let spend_big = ws_big.status_json()["spend_dollars"]
        .as_f64()
        .expect("spend");
    assert!(
        (spend_big - 1.45).abs() < 1e-9,
        "expected $1.45, got {spend_big}"
    );
}

#[test]
fn continue_seeds_missing_proxy_usage_from_prior_journal_checkpoint() {
    let ws = psm_ws();
    let mock1 = MockServer::start(vec![anthropic_json_final_turn(
        100_000, 100_000, 0, 20_000, "part1",
    )]);
    write_anthropic_config(&ws, &mock1.base_url, 10.0, json!({ "minutes": 1.0 }));
    let out1 = ws.run_builtin();
    assert!(
        out1.status.success(),
        "{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    std::fs::remove_dir_all(ws.run.join("proxy-usage")).expect("remove proxy-usage dir");

    let mock2 = MockServer::start(vec![anthropic_json_final_turn(
        50_000, 50_000, 0, 10_000, "part2",
    )]);
    write_anthropic_config(&ws, &mock2.base_url, 1.8, json!({}));
    let out2 = ws
        .command("continue")
        .output()
        .expect("run continue without proxy-usage dir");
    assert!(
        out2.status.success(),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out2.stdout),
        "smenos: the run ended: budget\n"
    );
    let run_journal = read(&ws.run.join("journal.jsonl"));
    assert!(
        !run_journal.contains("agent_journal_rejected"),
        "{run_journal}"
    );
    let spend = ws.status_json()["spend_dollars"].as_f64().expect("spend");
    assert!(
        (spend - 1.95).abs() < 1e-9,
        "expected seeded cumulative $1.95, got {spend}"
    );
}

#[test]
fn incremental_message_start_usage_with_nested_cache_creation_survives_live_stop() {
    let ws = psm_ws();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ant server");
    let addr = listener.local_addr().expect("local_addr");
    let (sent_tx, sent_rx) = mpsc::channel::<()>();
    let (hold_tx, hold_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept ant");
        let _ = read_http_request(&stream);
        let start_frame = format!(
            "data: {}\n\n",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_inc",
                    "type": "message",
                    "role": "assistant",
                    "content": [],
                    "usage": {
                        "input_tokens": 300_000,
                        "cache_creation": {
                            "ephemeral_5m_input_tokens": 150_000,
                            "ephemeral_1h_input_tokens": 50_000
                        },
                        "cache_read_input_tokens": 0,
                        "output_tokens": 0
                    }
                }
            })
        );
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{start_frame}\r\n",
            start_frame.len()
        );
        stream
            .write_all(head.as_bytes())
            .expect("write message_start chunk");
        stream.flush().expect("flush message_start chunk");
        sent_tx.send(()).expect("signal message_start sent");
        let _ = hold_rx.recv_timeout(STATE_WAIT);
    });
    write_anthropic_config(&ws, &format!("http://{addr}"), 10.0, json!({}));
    let run_child = ws
        .command("run")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn live run");
    sent_rx
        .recv_timeout(STATE_WAIT)
        .expect("wait message_start sent");
    let ledger_path = ws.run.join("proxy-usage/1.json");
    let started = Instant::now();
    loop {
        if let Ok(raw) = std::fs::read_to_string(&ledger_path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && val["input_tokens"] == 500_000
            && val["cache_write_input_tokens"] == 200_000
        {
            break;
        }
        assert!(
            started.elapsed() < STATE_WAIT,
            "timed out waiting for incremental ledger commit"
        );
        std::thread::yield_now();
    }
    let stop_out = ws.command("stop").output().expect("run smenos stop");
    assert!(
        stop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let _ = hold_tx.send(());
    let run_out = run_child.wait_with_output().expect("wait stopped run");
    assert!(server.join().is_ok());
    assert!(
        run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let spend = ws.status_json()["spend_dollars"].as_f64().expect("spend");
    assert!(
        (spend - 2.2).abs() < 1e-9,
        "expected incremental message_start spend $2.20, got {spend}"
    );
}

#[test]
fn status_skips_stale_proxy_usage_on_mismatched_leg_and_surfaces_corrupt_ledger() {
    let ws = psm_ws();
    let mock = MockServer::start(vec![anthropic_json_final_turn(
        100_000, 100_000, 0, 20_000, "done",
    )]);
    write_anthropic_config(&ws, &mock.base_url, 1.0, json!({}));
    let out = ws.run_builtin();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let leg_file = ws.run.join("agents/.leg-1");
    let saved_leg = read(&leg_file);
    let ledger_path = ws.run.join("proxy-usage/1.json");
    write_json(
        &ledger_path,
        &json!({"input_tokens": 900_000_000, "cached_input_tokens": 0, "output_tokens": 0}),
    );
    std::fs::write(&leg_file, "999\n").expect("write mismatched leg");
    let mismatched_spend = ws.status_json()["spend_dollars"].as_f64().expect("spend");
    assert!(
        mismatched_spend.abs() < 1e-9,
        "mismatched leg without read() must return 0 instead of reading stale proxy-usage/1.json, got {mismatched_spend}"
    );

    std::fs::write(&leg_file, &saved_leg).expect("restore matching leg");
    write_json(
        &ledger_path,
        &json!({"input_tokens": 200_000, "cached_input_tokens": 0, "cache_write_input_tokens": 100_000, "output_tokens": 20_000}),
    );
    let rep_out = ws
        .command("replace")
        .arg("1")
        .output()
        .expect("offline replace");
    assert!(rep_out.status.success());
    std::fs::create_dir_all(ws.run.join("agents/1")).expect("recreate crashed agents/1");
    std::fs::write(&leg_file, "1\n").expect("stale leg 1 marker after replace to leg 2");
    write_json(
        &ledger_path,
        &json!({"input_tokens": 900_000_000, "cached_input_tokens": 0, "output_tokens": 0}),
    );
    let post_replace_mismatch_spend = ws.status_json()["spend_dollars"].as_f64().expect("spend");
    assert!(
        (post_replace_mismatch_spend - 1.3).abs() < 1e-9,
        "crashed mid-replace mismatched leg must keep $1.30 retired spend without double-counting stale proxy-usage/1.json, got {post_replace_mismatch_spend}"
    );

    std::fs::write(&leg_file, "2\n").expect("set matching leg 2");
    std::fs::write(ws.run.join("agents/1/journal.jsonl"), "").expect("empty leg 2 journal");
    std::fs::write(&ledger_path, "{corrupt").expect("write corrupt ledger");
    let corrupt_out = ws
        .command("status")
        .output()
        .expect("status on corrupt ledger");
    assert!(!corrupt_out.status.success());
    assert!(
        String::from_utf8_lossy(&corrupt_out.stderr).contains("is not valid proxy usage JSON"),
        "{}",
        String::from_utf8_lossy(&corrupt_out.stderr)
    );

    write_json(
        &ledger_path,
        &json!({"input_tokens": 10, "cached_input_tokens": 99, "output_tokens": 0}),
    );
    let invalid_out = ws
        .command("status")
        .output()
        .expect("status on invalid counts ledger");
    assert!(!invalid_out.status.success());
    assert!(
        String::from_utf8_lossy(&invalid_out.stderr).contains("above input_tokens"),
        "{}",
        String::from_utf8_lossy(&invalid_out.stderr)
    );
}
