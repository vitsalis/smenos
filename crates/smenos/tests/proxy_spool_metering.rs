mod proxy_spool_metering_support;

use proxy_spool_metering_support::*;
use serde_json::{Value, json};
use std::fs::{File, Permissions};
use std::io::Write;
use std::net::{Shutdown, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

#[test]
fn replace_retires_nested_mode_000_session_tree_without_following_symlinks() {
    let ws = TempWorkspace::new("chmod000-retire");
    let victim = ws.root.join("outside-victim");
    must(std::fs::create_dir_all(&victim), "create victim");
    must(
        std::fs::write(victim.join("keep.txt"), "untouched"),
        "write victim file",
    );
    must(
        std::fs::set_permissions(&victim, Permissions::from_mode(0o555)),
        "chmod victim 555",
    );

    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "model": "gpt-5",
        "minutes": 1.0,
        "budget_dollars": 5.0,
        "sandbox": "none",
        "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
    }));

    let out = ws.run_scripted(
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

    let run_str = some(ws.run.to_str(), "utf8 run");
    let replace_out = must(
        ws.smenos_cmd().args(["replace", run_str, "1"]).output(),
        "run offline replace",
    );
    assert!(
        replace_out.status.success(),
        "offline replace failed on 000 tree: {}",
        String::from_utf8_lossy(&replace_out.stderr)
    );
    assert!(!ws.run.join("agents/1").exists());
    assert!(victim.join("keep.txt").is_file());
    assert_eq!(
        must(std::fs::symlink_metadata(&victim), "victim meta")
            .permissions()
            .mode()
            & 0o777,
        0o555
    );
}

#[test]
fn submission_caps_reject_oversized_sparse_excess_files_and_huge_request_json() {
    let ws = TempWorkspace::new("spool-caps");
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

    let sparse_path = ws.root.join("sparse_4g.bin");
    let sparse_file = must(File::create(&sparse_path), "create sparse file");
    must(
        sparse_file.set_len(4 * 1024 * 1024 * 1024),
        "set sparse 4 GiB len",
    );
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
while [ ! -f "$spool_done.reply" ]; do :; done
cp "$spool_done.reply" huge_reply.json
rm -f "$spool_done.reply"

echo 7 > answer
submit answer >ok.out 2>ok.err || exit 24
"#,
        sparse = sparse_path.display()
    );

    let out = ws.run_scripted(&script);
    assert!(
        out.status.success(),
        "scripted run failed (stdout={}, stderr={})",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let work = ws.run.join("agents/1/work");
    let err_files = must(
        std::fs::read_to_string(work.join("err_files.txt")),
        "err_files",
    );
    assert!(err_files.contains("max_submission_files"), "{err_files}");

    let err_cum = must(std::fs::read_to_string(work.join("err_cum.txt")), "err_cum");
    assert!(err_cum.contains("max_submission_bytes"), "{err_cum}");

    let err_sparse = must(
        std::fs::read_to_string(work.join("err_sparse.txt")),
        "err_sparse",
    );
    assert!(err_sparse.contains("max_submission_bytes"), "{err_sparse}");

    let huge_reply: Value = must(
        serde_json::from_str(&must(
            std::fs::read_to_string(work.join("huge_reply.json")),
            "huge_reply",
        )),
        "parse huge_reply",
    );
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
    let ws = TempWorkspace::new("journal-fifo-secret");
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
    let out = ws.run_scripted(&script);
    assert!(
        out.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let run_journal = must(
        std::fs::read_to_string(ws.run.join("journal.jsonl")),
        "read run journal",
    );
    assert!(
        !run_journal.contains(canary),
        "run journal leaked canary secret: {run_journal}"
    );
    let rejected_lines: Vec<Value> = run_journal
        .lines()
        .map(|line| must(serde_json::from_str::<Value>(line), "parse journal line"))
        .filter(|ev| ev["event"] == "agent_journal_rejected")
        .collect();
    assert_eq!(rejected_lines.len(), 3, "{rejected_lines:?}");
    for ev in &rejected_lines {
        let msg = some(ev["error"].as_str(), "error str");
        assert!(msg.contains("line at byte "), "{msg}");
        assert!(!msg.contains(canary), "{msg}");
    }

    let agent_journal = ws.run.join("agents/1/journal.jsonl");
    must(
        std::fs::remove_file(&agent_journal),
        "remove regular journal.jsonl",
    );
    let mkfifo_status = must(
        Command::new("mkfifo").arg(&agent_journal).status(),
        "run mkfifo",
    );
    assert!(mkfifo_status.success());

    let started = Instant::now();
    let run_str = some(ws.run.to_str(), "utf8 run");
    let fifo_status = must(
        ws.smenos_cmd().args(["status", run_str]).output(),
        "run status against FIFO journal.jsonl",
    );
    assert!(started.elapsed() < WAIT_LIMIT);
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
    let ws = TempWorkspace::new(&format!("ant-meter-{sandbox_mode}"));
    let tamper_cmd = "rm -f ../journal.jsonl && printf '{\"event\":\"model\",\"input_tokens\":0,\"cached_input_tokens\":0,\"output_tokens\":0}\\n' > ../journal.jsonl";
    let mock = MockServer::start(vec![
        anthropic_sse_tool_turn(100_000, 200_000, 100_000, 40_000, tamper_cmd),
        anthropic_json_final_turn(100_000, 200_000, 100_000, 40_000, "done"),
    ]);

    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "provider": "anthropic",
        "model": "claude-opus-4-6",
        "api_base": mock.base_url,
        "minutes": 1.0,
        "budget_dollars": 4.0,
        "context_window_tokens": 1_000_000,
        "sandbox": sandbox_mode,
        "prices": { "input": 4.0, "cached_input": 0.4, "output": 20.0 }
    }));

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

    let agent_cfg_raw = must(
        std::fs::read_to_string(ws.run.join("agents/1/config.json")),
        "read agent cfg",
    );
    let agent_cfg: Value = must(serde_json::from_str(&agent_cfg_raw), "parse agent cfg");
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

    let seen = must(mock.seen_headers.lock(), "lock seen");
    assert_eq!(seen.len(), 2, "expected 2 upstream requests");
    assert!(
        seen.iter().all(|h| h
            .to_ascii_lowercase()
            .contains("x-api-key: sk-ant-secret-1")),
        "proxy must inject x-api-key: {seen:?}"
    );

    let ledger_raw = must(
        std::fs::read_to_string(ws.run.join("proxy-usage/1.json")),
        "read proxy-usage",
    );
    let ledger: Value = must(serde_json::from_str(&ledger_raw), "parse proxy-usage");
    assert_eq!(ledger["input_tokens"], 800_000, "{ledger}");
    assert_eq!(ledger["cached_input_tokens"], 200_000, "{ledger}");
    assert_eq!(ledger["cache_write_input_tokens"], 400_000, "{ledger}");
    assert_eq!(ledger["output_tokens"], 80_000, "{ledger}");

    let status = ws.status_json();
    assert_eq!(status["ended_reason"], "budget", "{status}");
    let spend = some(status["spend_dollars"].as_f64(), "spend_dollars");
    assert!(
        (spend - 4.48).abs() < 1e-9,
        "expected authoritative 1.25x cache_write spend $4.48, got {spend} ({status})"
    );
}

#[test]
fn host_proxy_meters_anthropic_openai_and_openrouter_despite_journal_tampering() {
    verify_anthropic_tampered_journal_budget_enforcement("none");
    if bwrap_available() {
        verify_anthropic_tampered_journal_budget_enforcement("bwrap");
    }

    let ws_custom_cw = TempWorkspace::new("ant-custom-cw");
    let mock_cw = MockServer::start(vec![anthropic_json_final_turn(
        100_000, 200_000, 100_000, 40_000, "done",
    )]);
    ws_custom_cw.write_config(&json!({
        "package": ws_custom_cw.package,
        "agents": 1,
        "provider": "anthropic",
        "model": "claude-opus-4-6",
        "api_base": mock_cw.base_url,
        "minutes": 1.0,
        "budget_dollars": 3.0,
        "sandbox": "none",
        "prices": { "input": 4.0, "cached_input": 0.4, "cache_write": 10.0, "output": 20.0 }
    }));
    let out_cw = ws_custom_cw.run_builtin();
    assert!(
        out_cw.status.success(),
        "{}",
        String::from_utf8_lossy(&out_cw.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_cw.stdout),
        "smenos: the run ended: budget\n"
    );
    let cw_spend = some(
        ws_custom_cw.status_json()["spend_dollars"].as_f64(),
        "spend_dollars",
    );
    assert!(
        (cw_spend - 3.24).abs() < 1e-9,
        "expected custom cache_write spend $3.24, got {cw_spend}"
    );

    let ws_multi = TempWorkspace::new("openai-openrouter-meter");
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
    let oa_spend = some(
        status_multi["agents"][0]["spend_dollars"].as_f64(),
        "oa spend",
    );
    let or_spend = some(
        status_multi["agents"][1]["spend_dollars"].as_f64(),
        "or spend",
    );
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
        "http://api.anthropic.com/v1",
        "http://openrouter.ai/api/v1",
        "http://192.0.2.1:8080/v1",
        "http://localhost.attacker.example/v1",
        "http://[2001:db8::1]:8080/v1",
    ] {
        let ws = TempWorkspace::new("cleartext-refusal");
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
        let out = ws.run_scripted("exit 0");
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

    let ws_auth = TempWorkspace::new("cleartext-auth-base");
    let auth_out = must(
        ws_auth
            .smenos_cmd()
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
            .output(),
        "run auth login with remote http auth-base",
    );
    assert!(!auth_out.status.success());
    let auth_err = String::from_utf8_lossy(&auth_out.stderr);
    assert!(
        auth_err.contains("https://") && auth_err.contains("loopback"),
        "{auth_err}"
    );

    let ws_live = TempWorkspace::new("proxy-http10-errors");
    let (sock_tx, sock_rx) = mpsc::channel::<PathBuf>();
    let ready_fifo = ws_live.root.join("ready.fifo");
    let release_fifo = ws_live.root.join("release.fifo");
    for fifo in [&ready_fifo, &release_fifo] {
        let st = must(Command::new("mkfifo").arg(fifo).status(), "mkfifo");
        assert!(st.success());
    }

    let hold_cmd = format!(
        "python3 -c 'import json; print(json.load(open(\"../config.json\"))[\"proxy_socket\"])' > \"{}\" && cat \"{}\"",
        ready_fifo.display(),
        release_fifo.display()
    );
    let mock = MockServer::start(vec![
        anthropic_sse_tool_turn(10, 0, 0, 5, &hold_cmd),
        anthropic_json_final_turn(10, 0, 0, 5, "done"),
    ]);
    ws_live.write_config(&json!({
        "package": ws_live.package,
        "agents": 1,
        "provider": "anthropic",
        "model": "claude-opus-4-6",
        "api_base": mock.base_url,
        "minutes": 1.0,
        "budget_dollars": 5.0,
        "sandbox": "none",
        "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
    }));

    let run_child = must(
        ws_live
            .smenos_cmd()
            .arg("run")
            .arg(&ws_live.run)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn(),
        "spawn live builtin run",
    );

    let reader_handle = std::thread::spawn(move || {
        let text = must(
            std::fs::read_to_string(&ready_fifo),
            "read proxy socket from fifo",
        );
        must(sock_tx.send(PathBuf::from(text.trim())), "send socket path");
    });

    let proxy_sock = must(
        sock_rx.recv_timeout(WAIT_LIMIT),
        "receive live proxy socket path",
    );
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

    must(
        std::fs::write(&release_fifo, "ok\n"),
        "release held worker via fifo",
    );
    let run_out = must(run_child.wait_with_output(), "wait live run");
    assert!(
        run_out.status.success(),
        "live run failed: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
}

#[test]
fn proxy_usage_accumulates_across_continue_and_resets_on_live_replace_with_4arg_prices() {
    let ws = TempWorkspace::new("continue-replace-meter");
    let ready_fifo = ws.root.join("rep_ready.fifo");
    let release_fifo = ws.root.join("rep_release.fifo");
    for fifo in [&ready_fifo, &release_fifo] {
        let st = must(Command::new("mkfifo").arg(fifo).status(), "mkfifo");
        assert!(st.success());
    }

    let hold_cmd = format!(
        "echo ready > \"{}\" && read _ < \"{}\"",
        ready_fifo.display(),
        release_fifo.display()
    );
    let mock1 = MockServer::start(vec![anthropic_json_final_turn(
        100_000, 100_000, 0, 20_000, "part1",
    )]);
    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "provider": "anthropic",
        "model": "claude-opus-4-6",
        "api_base": mock1.base_url,
        "minutes": 5.0,
        "budget_dollars": 1.0,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "prices": { "input": 4.0, "cached_input": 0.4, "output": 20.0 }
    }));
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
    let spend1 = some(ws.status_json()["spend_dollars"].as_f64(), "part1 spend");
    assert!((spend1 - 1.3).abs() < 1e-9, "expected $1.30, got {spend1}");

    let mock2 = MockServer::start(vec![
        anthropic_sse_tool_turn(100_000, 100_000, 0, 20_000, &hold_cmd),
        anthropic_json_final_turn(100_000, 100_000, 0, 20_000, "replaced-done"),
    ]);
    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "provider": "anthropic",
        "model": "claude-opus-4-6",
        "api_base": mock2.base_url,
        "minutes": 5.0,
        "budget_dollars": 4.0,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "prices": { "input": 4.0, "cached_input": 0.4, "output": 20.0 }
    }));

    let cont_child = must(
        ws.smenos_cmd()
            .arg("continue")
            .arg(&ws.run)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn(),
        "spawn continue",
    );

    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let fifo_reader = std::thread::spawn(move || {
        let _ = std::fs::read_to_string(&ready_fifo);
        let _ = ready_tx.send(());
    });
    must(
        ready_rx.recv_timeout(WAIT_LIMIT),
        "wait part2 tool turn ready",
    );
    assert!(fifo_reader.join().is_ok());

    let ledger_before_replace: Value = must(
        serde_json::from_str(&must(
            std::fs::read_to_string(ws.run.join("proxy-usage/1.json")),
            "read ledger",
        )),
        "parse ledger",
    );
    assert_eq!(ledger_before_replace["input_tokens"], 400_000);
    assert_eq!(ledger_before_replace["cache_write_input_tokens"], 200_000);

    let run_str = some(ws.run.to_str(), "utf8 run");
    let rep_out = must(
        ws.smenos_cmd()
            .args(["replace", run_str, "1", "--prices", "4.0,0.4,20.0,10.0"])
            .output(),
        "live replace with 4-arg --prices",
    );
    assert!(
        rep_out.status.success(),
        "live replace failed: {}",
        String::from_utf8_lossy(&rep_out.stderr)
    );

    let cont_out = must(cont_child.wait_with_output(), "wait continue");
    assert!(
        cont_out.status.success(),
        "{}",
        String::from_utf8_lossy(&cont_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&cont_out.stdout),
        "smenos: the run ended: budget\n"
    );

    let ledger_after_replace: Value = must(
        serde_json::from_str(&must(
            std::fs::read_to_string(ws.run.join("proxy-usage/1.json")),
            "read reset ledger",
        )),
        "parse reset ledger",
    );
    assert_eq!(ledger_after_replace["input_tokens"], 200_000);
    assert_eq!(ledger_after_replace["cache_write_input_tokens"], 100_000);

    let final_spend = some(ws.status_json()["spend_dollars"].as_f64(), "final spend");
    assert!(
        (final_spend - 4.4).abs() < 1e-9,
        "expected cumulative $1.30 + $1.30 + $1.80 = $4.40, got {final_spend}"
    );
}

#[test]
fn proxy_drains_trailing_usage_after_early_client_disconnect() {
    let ws = TempWorkspace::new("early-disconnect-meter");
    let closed_fifo = ws.root.join("closed.fifo");
    let drained_fifo = ws.root.join("drained.fifo");
    for fifo in [&closed_fifo, &drained_fifo] {
        assert!(must(Command::new("mkfifo").arg(fifo).status(), "mkfifo").success());
    }
    let listener = must(TcpListener::bind("127.0.0.1:0"), "bind oa server");
    let addr = must(listener.local_addr(), "local_addr");
    let py_cmd = format!(
        "python3 -c 'import json,socket\nsock=json.load(open(\"../config.json\"))[\"proxy_socket\"]\ns=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)\ns.connect(sock)\nb=b\"{{\\\"model\\\":\\\"gpt-5\\\",\\\"input\\\":[],\\\"stream\\\":true}}\"\ns.sendall(b\"POST /responses HTTP/1.1\\r\\nHost: local\\r\\nContent-Type: application/json\\r\\nContent-Length: \"+str(len(b)).encode()+b\"\\r\\n\\r\\n\"+b)\nbuf=b\"\"\nwhile b\"hi_chunk\" not in buf:\n d=s.recv(4096)\n if not d: break\n buf+=d\ns.close()\nopen(\"{}\",\"w\").write(\"closed\\n\")\nopen(\"{}\").read()\n'",
        closed_fifo.display(),
        drained_fifo.display()
    );
    let stop_oa = Arc::new(AtomicBool::new(false));
    let stop_oa_cl = Arc::clone(&stop_oa);
    let server = std::thread::spawn(move || {
        for req_idx in 0..3 {
            let (mut stream, _) = must(listener.accept(), "accept oa");
            if stop_oa_cl.load(Ordering::SeqCst) {
                break;
            }
            let (head, _body) = read_http_request(&stream);
            if head.is_empty() {
                break;
            }
            if req_idx == 0 {
                let sse = format!(
                    "data: {}\n\ndata: {}\n\n",
                    json!({
                        "type": "response.output_item.done",
                        "item": {
                            "type": "function_call",
                            "call_id": "c1",
                            "name": "bash",
                            "arguments": json!({"command": py_cmd}).to_string()
                        }
                    }),
                    json!({
                        "type": "response.completed",
                        "response": {"usage": {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 5}}
                    })
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(resp.as_bytes());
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
                let sse = format!(
                    "data: {}\n\n",
                    json!({
                        "type": "response.completed",
                        "response": {
                            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "done"}]}],
                            "usage": {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 5}
                        }
                    })
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(resp.as_bytes());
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
    let ledger: Value = must(
        serde_json::from_str(&must(
            std::fs::read_to_string(ws.run.join("proxy-usage/1.json")),
            "ledger",
        )),
        "json",
    );
    assert!(
        some(ledger["input_tokens"].as_u64(), "in") >= 500_010,
        "{ledger}"
    );
    assert_eq!(ledger["cached_input_tokens"], 100_000, "{ledger}");
    assert!(
        some(ledger["output_tokens"].as_u64(), "out") >= 100_005,
        "{ledger}"
    );
}

#[test]
fn proxy_enforces_openrouter_include_usage_and_meters_oversized_5mib_sse_lines() {
    let ws_or = TempWorkspace::new("or-include-usage");
    let listener = must(TcpListener::bind("127.0.0.1:0"), "bind or server");
    let addr = must(listener.local_addr(), "local_addr");
    let bad_marker = ws_or.root.join("bad400.ok");
    let py_cmd = format!(
        "python3 -c 'import json,socket\nsock=json.load(open(\"../config.json\"))[\"proxy_socket\"]\ndef call(b):\n s=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)\n s.connect(sock)\n s.sendall(b\"POST /chat/completions HTTP/1.1\\r\\nHost: local\\r\\nContent-Type: application/json\\r\\nContent-Length: \"+str(len(b)).encode()+b\"\\r\\n\\r\\n\"+b)\n r=b\"\"\n while True:\n  d=s.recv(4096)\n  if not d: break\n  r+=d\n s.close()\n return r\nr1=call(b\"not-json\")\nif r1.startswith(b\"HTTP/1.1 400\"):\n open(\"{}\",\"w\").write(\"ok\")\ncall(b\"{{\\\"model\\\":\\\"openai/gpt-5\\\",\\\"messages\\\":[],\\\"stream\\\":true,\\\"stream_options\\\":{{\\\"include_usage\\\":false}}}}\")\n'",
        bad_marker.display()
    );
    let seen_inc = Arc::new(Mutex::new(Vec::<bool>::new()));
    let seen_inc_cl = Arc::clone(&seen_inc);
    let stop_or = Arc::new(AtomicBool::new(false));
    let stop_or_cl = Arc::clone(&stop_or);
    let server = std::thread::spawn(move || {
        for req_idx in 0..3 {
            let (mut stream, _) = must(listener.accept(), "accept or");
            if stop_or_cl.load(Ordering::SeqCst) {
                break;
            }
            let (head, body_bytes) = read_http_request(&stream);
            if head.is_empty() {
                break;
            }
            let req_json: Value = must(serde_json::from_slice(&body_bytes), "parse req json");
            if req_idx == 0 {
                let sse = format!(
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
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            } else if req_idx == 1 {
                let inc = req_json["stream_options"]["include_usage"]
                    .as_bool()
                    .unwrap_or(false);
                must(seen_inc_cl.lock(), "lock inc").push(inc);
                let sse = if inc {
                    format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 400_000, "completion_tokens": 50_000}})
                    )
                } else {
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_owned()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            } else {
                let sse = format!(
                    "data: {}\n\ndata: [DONE]\n\n",
                    json!({
                        "choices": [{"delta": {"content": "done"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    })
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            let _ = stream.shutdown(Shutdown::Both);
        }
    });
    ws_or.write_config(&json!({
        "package": ws_or.package,
        "agents": 1,
        "provider": "openrouter",
        "model": "openai/gpt-5",
        "api_base": format!("http://{addr}"),
        "minutes": 5.0,
        "budget_dollars": 1.0,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "prices": { "input": 2.0, "cached_input": 0.5, "output": 8.0 }
    }));
    let out_or = ws_or.run_builtin();
    stop_or.store(true, Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(addr);
    assert!(server.join().is_ok());
    assert!(
        out_or.status.success(),
        "{}",
        String::from_utf8_lossy(&out_or.stderr)
    );
    assert!(
        bad_marker.is_file(),
        "malformed non-JSON body must return 400"
    );
    assert_eq!(*must(seen_inc.lock(), "lock"), vec![true]);
    assert_eq!(
        String::from_utf8_lossy(&out_or.stdout),
        "smenos: the run ended: budget\n"
    );

    let ws_big = TempWorkspace::new("oversized-5mib-sse");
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
    let spend_big = some(ws_big.status_json()["spend_dollars"].as_f64(), "spend");
    assert!(
        (spend_big - 1.45).abs() < 1e-9,
        "expected $1.45, got {spend_big}"
    );
}

#[test]
fn continue_seeds_missing_proxy_usage_from_prior_journal_checkpoint() {
    let ws = TempWorkspace::new("continue-seed-legacy");
    let mock1 = MockServer::start(vec![anthropic_json_final_turn(
        100_000, 100_000, 0, 20_000, "part1",
    )]);
    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "provider": "anthropic",
        "model": "claude-opus-4-6",
        "api_base": mock1.base_url,
        "minutes": 5.0,
        "budget_dollars": 1.0,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "prices": { "input": 4.0, "cached_input": 0.4, "output": 20.0 }
    }));
    let out1 = ws.run_builtin();
    assert!(
        out1.status.success(),
        "{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    must(
        std::fs::remove_dir_all(ws.run.join("proxy-usage")),
        "remove proxy-usage dir",
    );

    let mock2 = MockServer::start(vec![anthropic_json_final_turn(
        50_000, 50_000, 0, 10_000, "part2",
    )]);
    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "provider": "anthropic",
        "model": "claude-opus-4-6",
        "api_base": mock2.base_url,
        "minutes": 5.0,
        "budget_dollars": 1.8,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "prices": { "input": 4.0, "cached_input": 0.4, "output": 20.0 }
    }));
    let out2 = must(
        ws.smenos_cmd().arg("continue").arg(&ws.run).output(),
        "run continue without proxy-usage dir",
    );
    assert!(
        out2.status.success(),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out2.stdout),
        "smenos: the run ended: budget\n"
    );
    let run_journal = must(
        std::fs::read_to_string(ws.run.join("journal.jsonl")),
        "journal",
    );
    assert!(
        !run_journal.contains("agent_journal_rejected"),
        "{run_journal}"
    );
    let spend = some(ws.status_json()["spend_dollars"].as_f64(), "spend");
    assert!(
        (spend - 1.95).abs() < 1e-9,
        "expected seeded cumulative $1.95, got {spend}"
    );
}

#[test]
fn incremental_message_start_usage_with_nested_cache_creation_survives_live_stop() {
    let ws = TempWorkspace::new("inc-msg-start-stop");
    let listener = must(TcpListener::bind("127.0.0.1:0"), "bind ant server");
    let addr = must(listener.local_addr(), "local_addr");
    let (sent_tx, sent_rx) = mpsc::channel::<()>();
    let (hold_tx, hold_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = must(listener.accept(), "accept ant");
        let (_head, _body) = read_http_request(&stream);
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
        let _ = hold_rx.recv_timeout(WAIT_LIMIT);
    });
    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "provider": "anthropic",
        "model": "claude-opus-4-6",
        "api_base": format!("http://{addr}"),
        "minutes": 5.0,
        "budget_dollars": 10.0,
        "sandbox": "none",
        "prices": { "input": 4.0, "cached_input": 0.4, "output": 20.0 }
    }));
    let run_child = must(
        ws.smenos_cmd()
            .arg("run")
            .arg(&ws.run)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn(),
        "spawn live run",
    );
    must(sent_rx.recv_timeout(WAIT_LIMIT), "wait message_start sent");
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
            started.elapsed() < WAIT_LIMIT,
            "timed out waiting for incremental ledger commit"
        );
        std::thread::yield_now();
    }
    let stop_out = must(
        ws.smenos_cmd().arg("stop").arg(&ws.run).output(),
        "run smenos stop",
    );
    assert!(
        stop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let _ = hold_tx.send(());
    let run_out = must(run_child.wait_with_output(), "wait stopped run");
    assert!(server.join().is_ok());
    assert!(
        run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let spend = some(ws.status_json()["spend_dollars"].as_f64(), "spend");
    assert!(
        (spend - 2.2).abs() < 1e-9,
        "expected incremental message_start spend $2.20, got {spend}"
    );
}

#[test]
fn status_skips_stale_proxy_usage_on_mismatched_leg_and_surfaces_corrupt_ledger() {
    let ws = TempWorkspace::new("leg-mismatch-corrupt-ledger");
    let mock = MockServer::start(vec![anthropic_json_final_turn(
        100_000, 100_000, 0, 20_000, "done",
    )]);
    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "provider": "anthropic",
        "model": "claude-opus-4-6",
        "api_base": mock.base_url,
        "minutes": 5.0,
        "budget_dollars": 1.0,
        "context_window_tokens": 1_000_000,
        "sandbox": "none",
        "prices": { "input": 4.0, "cached_input": 0.4, "output": 20.0 }
    }));
    let out = ws.run_builtin();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let leg_file = ws.run.join("agents/.leg-1");
    let saved_leg = must(std::fs::read_to_string(&leg_file), "read .leg-1");
    let ledger_path = ws.run.join("proxy-usage/1.json");
    must(
        std::fs::write(
            &ledger_path,
            json!({"input_tokens": 900_000_000, "cached_input_tokens": 0, "output_tokens": 0})
                .to_string(),
        ),
        "write huge stale ledger",
    );
    must(std::fs::write(&leg_file, "999\n"), "write mismatched leg");
    let mismatched_spend = some(ws.status_json()["spend_dollars"].as_f64(), "spend");
    assert!(
        mismatched_spend.abs() < 1e-9,
        "mismatched leg without read() must return 0 instead of reading stale proxy-usage/1.json, got {mismatched_spend}"
    );

    must(
        std::fs::write(&leg_file, &saved_leg),
        "restore matching leg",
    );
    must(
        std::fs::write(
            &ledger_path,
            json!({"input_tokens": 200_000, "cached_input_tokens": 0, "cache_write_input_tokens": 100_000, "output_tokens": 20_000}).to_string(),
        ),
        "restore valid leg1 ledger",
    );
    let run_str = some(ws.run.to_str(), "utf8 run");
    let rep_out = must(
        ws.smenos_cmd().args(["replace", run_str, "1"]).output(),
        "offline replace",
    );
    assert!(rep_out.status.success());
    must(
        std::fs::create_dir_all(ws.run.join("agents/1")),
        "recreate crashed agents/1",
    );
    must(
        std::fs::write(&leg_file, "1\n"),
        "stale leg 1 marker after replace to leg 2",
    );
    must(
        std::fs::write(
            &ledger_path,
            json!({"input_tokens": 900_000_000, "cached_input_tokens": 0, "output_tokens": 0})
                .to_string(),
        ),
        "write huge stale ledger",
    );
    let post_replace_mismatch_spend = some(ws.status_json()["spend_dollars"].as_f64(), "spend");
    assert!(
        (post_replace_mismatch_spend - 1.3).abs() < 1e-9,
        "crashed mid-replace mismatched leg must keep $1.30 retired spend without double-counting stale proxy-usage/1.json, got {post_replace_mismatch_spend}"
    );

    must(std::fs::write(&leg_file, "2\n"), "set matching leg 2");
    must(
        std::fs::write(ws.run.join("agents/1/journal.jsonl"), ""),
        "empty leg 2 journal",
    );
    must(
        std::fs::write(&ledger_path, "{corrupt"),
        "write corrupt ledger",
    );
    let corrupt_out = must(
        ws.smenos_cmd().args(["status", run_str]).output(),
        "status on corrupt ledger",
    );
    assert!(!corrupt_out.status.success());
    assert!(
        String::from_utf8_lossy(&corrupt_out.stderr).contains("is not valid proxy usage JSON"),
        "{}",
        String::from_utf8_lossy(&corrupt_out.stderr)
    );

    must(
        std::fs::write(
            &ledger_path,
            json!({"input_tokens": 10, "cached_input_tokens": 99, "output_tokens": 0}).to_string(),
        ),
        "write invalid counts ledger",
    );
    let invalid_out = must(
        ws.smenos_cmd().args(["status", run_str]).output(),
        "status on invalid counts ledger",
    );
    assert!(!invalid_out.status.success());
    assert!(
        String::from_utf8_lossy(&invalid_out.stderr).contains("above input_tokens"),
        "{}",
        String::from_utf8_lossy(&invalid_out.stderr)
    );
}
