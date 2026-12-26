use super::*;
use std::fs::{File, Permissions};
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

    let sparse_path = ws.root.join("sparse_64k.bin");
    let sparse_file = File::create(&sparse_path).expect("create sparse file");
    sparse_file.set_len(65_536).expect("set sparse 64 KiB len");
    drop(sparse_file);

    let script = format!(
        r#"
echo 1 > f1
echo 2 > f2
echo 3 > f3
if submit f1 f2 f3 >err_files.out 2>err_files.txt; then
    exit 21
fi

dd if=/dev/zero of=part_a.bin bs=1000 count=3 2>/dev/null
dd if=/dev/zero of=part_b.bin bs=1000 count=3 2>/dev/null
if submit part_a.bin part_b.bin >err_cum.out 2>err_cum.txt; then
    exit 22
fi

cp --sparse=always "{sparse}" answer
if submit answer >err_sparse.out 2>err_sparse.txt; then
    exit 23
fi

spool_tmp="$SMENOS_RUN/submit/1/999999-huge.tmp"
spool_done="$SMENOS_RUN/submit/1/999999-huge"
mkdir -p "$spool_tmp"
echo 7 > "$spool_tmp/att.answer"
python3 -c '
import json, sys
pad = " " * (1048576 + 64)
sys.stdout.write("{{\"files\":[\"answer\"]}}" + pad)
' > "$spool_tmp/request.json"
mv "$spool_tmp" "$spool_done"
python3 - "$spool_done.reply" <<'PY'
import ctypes, os, sys
target = sys.argv[1]
if not os.path.isfile(target):
    libc = ctypes.CDLL("libc.so.6")
    fd = libc.inotify_init()
    libc.inotify_add_watch(fd, os.path.dirname(target).encode(), 0x3FC)
    while not os.path.isfile(target):
        os.read(fd, 4096)
    os.close(fd)
PY
cp "$spool_done.reply" huge_reply.json
rm -f "$spool_done.reply"

echo 7 > answer
submit answer >ok.out 2>ok.err || exit 24
"#,
        sparse = sparse_path.display()
    );

    let out = ws.run_raw_scripted(&script);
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

    let err_sparse = read(&ws.work(1, "err_sparse.txt"));
    assert!(err_sparse.contains("max_submission_bytes"), "{err_sparse}");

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

    let started = Instant::now();
    let fifo_status = ws
        .command("status")
        .output()
        .expect("run status against FIFO journal.jsonl");
    assert!(started.elapsed() < STATE_WAIT);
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
    let openai_sse_tool = MockReply {
        content_type: "text/event-stream",
        body: format!(
            "data: {}\n\ndata: {}\n\n",
            json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "bash",
                    "arguments": json!({"command": "rm -f ../journal.jsonl"}).to_string()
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
        ),
    };
    let openai_json_done = MockReply {
        content_type: "application/json",
        body: json!({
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
        .to_string(),
    };
    let mock_oa = MockServer::start(vec![openai_sse_tool, openai_json_done]);

    let or_sse_tool = MockReply {
        content_type: "text/event-stream",
        body: format!(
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
                                "arguments": json!({"command": ": > ../journal.jsonl"}).to_string()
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
        ),
    };
    let or_json_done = MockReply {
        content_type: "application/json",
        body: json!({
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
        .to_string(),
    };
    let mock_or = MockServer::start(vec![or_sse_tool, or_json_done]);

    ws_multi.write_config(&json!({
        "package": ws_multi.package,
        "minutes": 0.5,
        "budget_dollars": 2.5,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "agents": [
            {
                "name": "oa",
                "provider": "openai-responses",
                "model": "gpt-5",
                "api_base": mock_oa.base_url,
                "prices": { "input": 2.0, "cached_input": 0.5, "output": 8.0 }
            },
            {
                "name": "or",
                "provider": "openrouter",
                "model": "openai/gpt-5",
                "api_base": mock_or.base_url,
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
    let status_multi = ws_multi.status_json();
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
}

#[test]
fn proxy_rejects_http10_emits_descriptive_error_bodies_and_refuses_remote_cleartext_http() {
    for bad_base in [
        "http://api.openai.com/v1",
        "http://localhost.attacker.example/v1",
        "http://[2001:db8::1]:8080/v1",
    ] {
        let ws = psm_ws();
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
        let out = ws.run_raw_scripted("exit 0");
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
        let _ = std::fs::read_to_string(&ready_fifo);
        let _ = ready_tx.send(());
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
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.flush();
                let _ = std::fs::read_to_string(&closed_fifo);
                let _ = stream.write_all(pad.as_bytes());
                let _ = stream.flush();
                let _ = stream.write_all(tail.as_bytes());
                let _ = stream.flush();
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
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.flush();
        let _ = sent_tx.send(());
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
