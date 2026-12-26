use super::*;

#[test]
fn test_judge_command_bwrap_preflight_proxy_and_chunked_unix_http() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("tests dir")
        .join(format!(
            "test-judge-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
    let pkg = root.join("pkg");
    let cfg_dir = root.join("cfg");
    std::fs::create_dir_all(pkg.join("judge")).expect("mkdir judge");
    std::fs::create_dir_all(pkg.join("baseline")).expect("mkdir baseline");
    std::fs::create_dir_all(cfg_dir.join("accounts/judge-acct")).expect("mkdir account");
    std::fs::write(
        cfg_dir.join("accounts/judge-acct/auth.json"),
        json!({"provider": "openai-responses", "api_key": "sk-judge-test"}).to_string(),
    )
    .expect("write auth");
    std::fs::write(pkg.join("brief.md"), "Test package.\n").expect("write brief");
    std::fs::write(pkg.join("baseline/answer"), "42\n").expect("write baseline");
    std::fs::write(
        pkg.join("manifest.json"),
        json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "sandbox": "bwrap",
                "command": r#"python3 - <<'PY'
import http.client, json, os, socket

class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, socket_path, timeout=30):
        super().__init__("localhost", timeout=timeout)
        self._socket_path = socket_path
    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._socket_path)
        self.sock = sock

val = open("answer").read().strip()
if val == "reject":
    print(json.dumps({"status": "invalid", "code": "bad_value", "feedback": "rejected value\ndetail line"}))
elif val == "crash":
    raise RuntimeError("judge boom")
elif val == "probe-proxy":
    sock = os.environ["SMENOS_PROXY_SOCKET"]
    conn = UnixHTTPConnection(sock)
    conn.request("GET", "/wrong-path")
    resp = conn.getresponse()
    body = resp.read().decode("utf-8", "replace")
    ok = (sock == "/run/smenos-proxy.sock") and (resp.status in (403, 404, 405))
    if ok:
        print(json.dumps({"status": "valid", "score": float(resp.status), "feedback": f"proxy status={resp.status} body={body}"}))
    else:
        print(json.dumps({"status": "invalid", "feedback": f"sock={sock} status={resp.status}"}))
else:
    print(json.dumps({"status": "valid", "score": float(val), "feedback": f"scored {val}"}))
PY"#,
                "time_limit_seconds": 30,
                "memory_bytes": 134217728,
            },
        })
        .to_string(),
    )
    .expect("write manifest.json");

    let base_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .args(["test-judge", pkg.to_str().expect("utf8")])
        .output()
        .expect("test-judge default baseline");
    assert_eq!(
        base_out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&base_out.stdout),
        String::from_utf8_lossy(&base_out.stderr)
    );
    let base_stdout = String::from_utf8(base_out.stdout).expect("utf8");
    assert!(base_stdout.contains("judge\tvalid\n"), "{base_stdout}");
    assert!(base_stdout.contains("measure\t42\n"), "{base_stdout}");
    assert!(base_stdout.contains("scored 42"), "{base_stdout}");

    let sub_reject = root.join("sub-reject");
    std::fs::create_dir_all(&sub_reject).expect("mkdir sub-reject");
    std::fs::write(sub_reject.join("answer"), "reject\n").expect("write reject");
    let rej_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .args([
            "test-judge",
            pkg.to_str().expect("utf8"),
            sub_reject.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("test-judge reject --json");
    assert_eq!(rej_out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&rej_out.stderr), "");
    let rej_json: Value = serde_json::from_slice(&rej_out.stdout).expect("parse reject json");
    assert_eq!(rej_json["judge"], "invalid");
    assert_eq!(rej_json["valid"], false);
    assert_eq!(rej_json["code"], "bad_value");
    assert_eq!(rej_json["feedback"], "rejected value\ndetail line");

    let sub_crash = root.join("sub-crash");
    std::fs::create_dir_all(&sub_crash).expect("mkdir sub-crash");
    std::fs::write(sub_crash.join("answer"), "crash\n").expect("write crash");
    let crash_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .args([
            "test-judge",
            pkg.to_str().expect("utf8"),
            sub_crash.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("test-judge crash --json");
    assert_eq!(crash_out.status.code(), Some(1));
    let crash_json: Value = serde_json::from_slice(&crash_out.stdout).expect("parse crash json");
    assert_eq!(crash_json["judge"], "judge_fault");
    assert_eq!(crash_json["fault"], "judge_error");

    let sub_proxy = root.join("sub-proxy");
    std::fs::create_dir_all(&sub_proxy).expect("mkdir sub-proxy");
    std::fs::write(sub_proxy.join("answer"), "probe-proxy\n").expect("write probe-proxy");
    let proxy_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .args([
            "test-judge",
            pkg.to_str().expect("utf8"),
            sub_proxy.to_str().expect("utf8"),
            "--model",
            "openai:gpt-5:judge-acct",
            "--json",
        ])
        .output()
        .expect("test-judge --model");
    assert_eq!(
        proxy_out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&proxy_out.stdout),
        String::from_utf8_lossy(&proxy_out.stderr)
    );
    let proxy_json: Value = serde_json::from_slice(&proxy_out.stdout).expect("parse proxy json");
    assert_eq!(proxy_json["valid"], true);

    let bad_acct_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .args([
            "test-judge",
            pkg.to_str().expect("utf8"),
            sub_proxy.to_str().expect("utf8"),
            "--model",
            "openai:gpt-5:missing-acct",
        ])
        .output()
        .expect("test-judge missing acct");
    assert_eq!(bad_acct_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&bad_acct_out.stderr).contains("missing-acct"),
        "{}",
        String::from_utf8_lossy(&bad_acct_out.stderr)
    );

    let pkg_none = root.join("pkg-none");
    std::fs::create_dir_all(pkg_none.join("baseline")).expect("mkdir pkg-none baseline");
    std::fs::write(pkg_none.join("brief.md"), "No sandbox package.\n").expect("write brief");
    std::fs::write(pkg_none.join("baseline/answer"), "1\n").expect("write baseline");
    std::fs::write(
        pkg_none.join("manifest.json"),
        json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "sandbox": "none",
                "command": r#"echo '{"status":"valid","score":1,"feedback":"ok"}'"#,
                "time_limit_seconds": 30,
                "memory_bytes": 134217728,
            },
        })
        .to_string(),
    )
    .expect("write pkg-none manifest.json");
    let none_proxy_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .args([
            "test-judge",
            pkg_none.to_str().expect("utf8"),
            "--model",
            "openai:gpt-5:missing-acct",
        ])
        .output()
        .expect("test-judge sandbox none --model");
    assert_eq!(none_proxy_out.status.code(), Some(1));
    let none_proxy_err = String::from_utf8_lossy(&none_proxy_out.stderr);
    assert!(
        none_proxy_err.contains("bwrap") && !none_proxy_err.contains("auth login"),
        "{none_proxy_err}"
    );

    let forbidden_tmp_cache = PathBuf::from(format!(
        "/tmp/smenos-test-judge-no-create-{}",
        std::process::id()
    ));
    let forbidden_pkg_cache = pkg.join(".cache");
    let _ = std::fs::remove_dir_all(&forbidden_tmp_cache);
    let _ = std::fs::remove_dir_all(&forbidden_pkg_cache);
    let scratch_guard_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .env_remove("XDG_RUNTIME_DIR")
        .env("XDG_CACHE_HOME", &forbidden_tmp_cache)
        .env("HOME", &pkg)
        .args(["test-judge", pkg.to_str().expect("utf8")])
        .output()
        .expect("test-judge forbidden scratch base");
    assert_eq!(
        scratch_guard_out.status.code(),
        Some(0),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&scratch_guard_out.stdout),
        String::from_utf8_lossy(&scratch_guard_out.stderr)
    );
    assert!(
        !forbidden_tmp_cache.exists(),
        "must not create rejected XDG_CACHE_HOME under /tmp"
    );
    assert!(
        !forbidden_pkg_cache.exists(),
        "must not create rejected HOME/.cache inside package"
    );

    let sub_reserved = root.join("sub-reserved");
    std::fs::create_dir_all(&sub_reserved).expect("mkdir sub-reserved");
    std::fs::write(sub_reserved.join("record.json"), "{}\n").expect("write record.json");
    let res_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .args([
            "test-judge",
            pkg.to_str().expect("utf8"),
            sub_reserved.to_str().expect("utf8"),
        ])
        .output()
        .expect("test-judge reserved record.json");
    assert_eq!(res_out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&res_out.stderr).contains("record.json"),
        "{}",
        String::from_utf8_lossy(&res_out.stderr)
    );

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind chunked upstream");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0_usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, val)) = trimmed.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = val.trim().parse().unwrap_or(0);
                }
            }
            if content_length > 0 {
                let mut discard = vec![0_u8; content_length];
                let _ = reader.read_exact(&mut discard);
            }
            let part1 = r#"{"score":99.5,"usage":{"input_tokens":1000,"output_tokens":500},"#;
            let part2 = r#""note":"chunked-ok"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                part1.len(),
                part1,
                part2.len(),
                part2
            );
            let mut writer = stream;
            let _ = writer.write_all(resp.as_bytes());
            let _ = writer.flush();
        }
    });

    let chunked_swarm = Swarm::new(&[r#"
echo ok > answer
n=$(submit answer) || exit 2
await judged "$n"
exit 1
"#]);
    chunked_swarm.add_account(
        "judge-acct",
        &read(&cfg_dir.join("accounts/judge-acct/auth.json")),
    );
    let chunked_swarm = chunked_swarm
        .with(
            "judge_model",
            json!({
                "provider": "openai-responses",
                "model": "gpt-5.4",
                "api_base": format!("http://127.0.0.1:{port}/v1"),
                "account": "judge-acct",
                "prices": { "input": 1.0, "cached_input": 0.5, "output": 2.0 },
            }),
        )
        .with("judge_budget_dollars", json!(5.0))
        .judge_json(json!({
            "sandbox": "bwrap",
            "command": r#"python3 - <<'PY'
import http.client, json, os, socket

class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, socket_path, timeout=30):
        super().__init__("localhost", timeout=timeout)
        self._socket_path = socket_path
    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._socket_path)
        self.sock = sock

conn = UnixHTTPConnection(os.environ["SMENOS_PROXY_SOCKET"])
conn.request(
    "POST",
    "/responses",
    body=json.dumps({"model": "gpt-5.4", "input": "score"}),
    headers={"Content-Type": "application/json"},
)
resp = conn.getresponse()
data = json.loads(resp.read().decode("utf-8"))
print(json.dumps({"status": "valid", "score": data["score"], "feedback": data["note"]}))
PY"#,
            "objective": { "kind": "single-direction", "direction": "higher" },
            "time_limit_seconds": 30,
            "memory_bytes": 134217728,
        }));
    chunked_swarm.ended("agents_ended");
    let r1 = chunked_swarm.result("1", 1);
    assert_eq!(r1["verdict"], "valid", "{r1}");
    assert_eq!(r1["measure"], 99.5, "{r1}");
    assert_eq!(r1["feedback"], "chunked-ok", "{r1}");
    let chunked_status = chunked_swarm.status();
    assert!(
        chunked_status.contains("judge_spend\t$0.0020 / $5.00\n"),
        "{chunked_status}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn markdown_docs_config_and_judge_blocks_parse_cleanly() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root");
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("tests tmpdir")
        .join(format!(
            "md-config-extractor-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
    let config_dir = root.join("smenos-config");
    let ensure_account = |account: &str, provider: &str| {
        let dir = config_dir.join("accounts").join(account);
        std::fs::create_dir_all(&dir).expect("create account dir");
        std::fs::write(
            dir.join("auth.json"),
            json!({ "provider": provider, "api_key": format!("sk-doc-{account}") }).to_string(),
        )
        .expect("write doc account auth");
    };
    for (account, provider) in [
        ("openai", "openai-responses"),
        ("anthropic", "anthropic"),
        ("openrouter", "openrouter"),
    ] {
        ensure_account(account, provider);
    }

    let agent_sh = root.join("exit1.sh");
    std::fs::write(&agent_sh, "#!/bin/sh\nexit 1\n").expect("write exit1 agent");
    std::fs::set_permissions(&agent_sh, std::fs::Permissions::from_mode(0o755))
        .expect("chmod exit1 agent");

    let doc_files = [
        "README.md",
        "docs/configuration.md",
        "docs/packages.md",
        "docs/security.md",
    ];
    let mut config_blocks_checked = 0_usize;
    let mut manifest_blocks_checked = 0_usize;
    let mut readme_jsonc_checked = 0_usize;

    for rel_doc in doc_files {
        let doc_path = repo_root.join(rel_doc);
        let markdown = read(&doc_path);
        for (block_index, (lang, raw_body)) in extract_markdown_json_blocks(&markdown)
            .into_iter()
            .enumerate()
        {
            let cleaned = if lang == "jsonc" {
                strip_jsonc_comments(&raw_body)
            } else {
                raw_body.clone()
            };
            let parsed: Value = serde_json::from_str(&cleaned).unwrap_or_else(|error| {
                panic!(
                    "{rel_doc} block #{block_index} ({lang}) is invalid JSON: {error}\n{cleaned}"
                )
            });
            let Some(obj) = parsed.as_object() else {
                continue;
            };

            let case_root = root.join(format!(
                "{}-{}",
                rel_doc.replace(['/', '.'], "_"),
                block_index
            ));
            let workspace = case_root.join("workspace");
            let run_dir = workspace.join("runs/run-1");
            let package_dir = workspace.join("my-problem");
            std::fs::create_dir_all(&run_dir).expect("mkdir run_dir");
            std::fs::create_dir_all(package_dir.join("judge")).expect("mkdir package judge");
            std::fs::create_dir_all(package_dir.join("public")).expect("mkdir package public");
            std::fs::write(package_dir.join("brief.md"), "Solve the problem.\n")
                .expect("write brief.md");
            std::fs::write(
                package_dir.join("judge/score.py"),
                "print('{\"status\":\"valid\",\"score\":1}')\n",
            )
            .expect("write score.py");
            for focus_root in [&run_dir, &workspace] {
                std::fs::create_dir_all(focus_root.join("focus")).expect("mkdir focus");
                std::fs::write(focus_root.join("focus/lens-a.md"), "Lens A brief.\n")
                    .expect("write lens-a");
                std::fs::write(focus_root.join("focus/lens-b.md"), "Lens B brief.\n")
                    .expect("write lens-b");
                std::fs::write(focus_root.join("brief.md"), "General brief.\n")
                    .expect("write brief");
            }

            if obj.contains_key("package") && obj.contains_key("agents") {
                let pkg_str = obj["package"].as_str().unwrap_or_else(|| {
                    panic!("{rel_doc} block #{block_index}: package must be string")
                });
                let pkg_path = if Path::new(pkg_str).is_absolute() {
                    PathBuf::from(pkg_str)
                } else {
                    run_dir.join(pkg_str)
                };
                if !pkg_path.exists() {
                    std::fs::create_dir_all(pkg_path.join("public"))
                        .expect("mkdir custom package public");
                    std::fs::write(pkg_path.join("brief.md"), "Solve the problem.\n")
                        .expect("write custom brief.md");
                }
                let mut roles_map = serde_json::Map::new();
                roles_map.insert("worker".to_owned(), json!("seed"));
                if let Some(agents_arr) = obj["agents"].as_array() {
                    for entry in agents_arr {
                        for key in ["name", "role"] {
                            if let Some(rname) = entry.get(key).and_then(Value::as_str) {
                                roles_map.insert(rname.to_owned(), json!("seed"));
                            }
                        }
                    }
                } else if let Some(agents_obj) = obj["agents"].as_object() {
                    for rname in agents_obj.keys() {
                        roles_map.insert(rname.clone(), json!("seed"));
                    }
                }
                let judge_sandbox = if obj.contains_key("judge_model") {
                    "bwrap"
                } else {
                    "none"
                };
                std::fs::write(
                    pkg_path.join("manifest.json"),
                    json!({
                        "roles": roles_map,
                        "objective": { "kind": "single-direction", "direction": "lower" },
                        "judge": {
                            "command": "echo '{\"status\":\"valid\",\"score\":1}'",
                            "sandbox": judge_sandbox,
                            "time_limit_seconds": 30,
                            "memory_bytes": 67108864,
                        },
                    })
                    .to_string(),
                )
                .expect("write fixture manifest.json");

                let canon_run = run_dir.canonicalize().expect("canon run");
                let canon_pkg = pkg_path.canonicalize().unwrap_or_else(|error| {
                    panic!(
                        "{rel_doc} block #{block_index}: package {pkg_str:?} missing at {}: {error}",
                        pkg_path.display()
                    )
                });
                assert!(
                    !canon_run.starts_with(&canon_pkg) && !canon_pkg.starts_with(&canon_run),
                    "{rel_doc} block #{block_index}: run {} and package {} overlap (package={pkg_str:?})",
                    canon_run.display(),
                    canon_pkg.display()
                );

                let top_provider = obj
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("openai-responses");
                if let Some(acct) = obj.get("account").and_then(Value::as_str) {
                    ensure_account(acct, top_provider);
                }
                if let Some(agents_arr) = obj["agents"].as_array() {
                    for entry in agents_arr {
                        let entry_provider = entry
                            .get("provider")
                            .and_then(Value::as_str)
                            .unwrap_or(top_provider);
                        if let Some(acct) = entry.get("account").and_then(Value::as_str) {
                            ensure_account(acct, entry_provider);
                        }
                        if let Some(brief_str) = entry.get("brief").and_then(Value::as_str) {
                            let brief_path = if Path::new(brief_str).is_absolute() {
                                PathBuf::from(brief_str)
                            } else {
                                run_dir.join(brief_str)
                            };
                            if !brief_path.exists() {
                                if let Some(parent) = brief_path.parent() {
                                    std::fs::create_dir_all(parent).expect("mkdir brief parent");
                                }
                                std::fs::write(&brief_path, "Doc brief fixture.\n")
                                    .expect("write brief fixture");
                            }
                        }
                    }
                }
                for spec_key in ["judge_model", "referee_model"] {
                    if let Some(spec_obj) = obj.get(spec_key).and_then(Value::as_object) {
                        let prov = spec_obj
                            .get("provider")
                            .and_then(Value::as_str)
                            .unwrap_or(top_provider);
                        if let Some(acct) = spec_obj.get("account").and_then(Value::as_str) {
                            ensure_account(acct, prov);
                        }
                    }
                }

                std::fs::write(run_dir.join("config.json"), &cleaned)
                    .expect("write doc config.json");

                let status_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
                    .env("SMENOS_CONFIG_DIR", &config_dir)
                    .current_dir(&workspace)
                    .args(["status", "./runs/run-1"])
                    .output()
                    .expect("status doc config");
                assert_eq!(
                    status_out.status.code(),
                    Some(1),
                    "{rel_doc} block #{block_index}: unexpected status exit: stdout={} stderr={}",
                    String::from_utf8_lossy(&status_out.stdout),
                    String::from_utf8_lossy(&status_out.stderr)
                );
                let status_err = String::from_utf8_lossy(&status_out.stderr);
                assert!(
                    status_err.contains("never ran; start it with `smenos run`"),
                    "{rel_doc} block #{block_index} failed `smenos status` config parse: {status_err}"
                );

                let run_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
                    .env("SMENOS_CONFIG_DIR", &config_dir)
                    .env("SMENOS_TEST_AGENT_PROGRAM", &agent_sh)
                    .env("SMENOS_TEST_CONTINUE_WAIT_SECONDS", "0")
                    .current_dir(&workspace)
                    .args(["run", "./runs/run-1"])
                    .output()
                    .expect("run doc config preflight");
                assert!(
                    run_dir.join("journal.jsonl").exists(),
                    "{rel_doc} block #{block_index} refused by `smenos run` preflight: stdout={} stderr={}",
                    String::from_utf8_lossy(&run_out.stdout),
                    String::from_utf8_lossy(&run_out.stderr),
                );
                config_blocks_checked += 1;
                if rel_doc == "README.md" && lang == "jsonc" {
                    readme_jsonc_checked += 1;
                }
            } else if obj.contains_key("judge") && obj.contains_key("objective") {
                std::fs::write(package_dir.join("manifest.json"), &cleaned)
                    .expect("write doc manifest.json");
                if let Some(roles_obj) = obj.get("roles").and_then(Value::as_object) {
                    std::fs::create_dir_all(package_dir.join("roles")).expect("mkdir pkg roles");
                    for rname in roles_obj.keys() {
                        let role_md = package_dir.join("roles").join(format!("{rname}.md"));
                        if !role_md.exists() {
                            std::fs::write(role_md, format!("Role {rname}.\n"))
                                .expect("write role md");
                        }
                    }
                }
                let first_role = obj
                    .get("roles")
                    .and_then(Value::as_object)
                    .and_then(|m| m.keys().next())
                    .cloned();
                let agents_val = match first_role {
                    Some(ref rname) if rname != "worker" => json!([{ "name": rname, "count": 1 }]),
                    _ => json!(1),
                };
                let mut minimal_run = json!({
                    "package": "../../my-problem",
                    "agents": agents_val,
                    "model": "gpt-5.4",
                    "minutes": 1.0,
                    "budget_dollars": 25.0,
                    "sandbox": "bwrap",
                    "context_window_tokens": 1_000_000,
                    "prices": { "input": 2.5, "cached_input": 0.25, "output": 15.0 },
                });
                if obj["judge"].get("sandbox").and_then(Value::as_str) == Some("none") {
                    minimal_run["sandbox"] = json!("none");
                }
                std::fs::write(run_dir.join("config.json"), minimal_run.to_string())
                    .expect("write minimal run config for manifest block");

                let check_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
                    .env("SMENOS_CONFIG_DIR", &config_dir)
                    .current_dir(&workspace)
                    .args(["check", "./my-problem"])
                    .output()
                    .expect("smenos check package");
                assert!(
                    check_out.status.success(),
                    "{rel_doc} manifest block #{block_index} refused by `smenos check`: stdout={} stderr={}",
                    String::from_utf8_lossy(&check_out.stdout),
                    String::from_utf8_lossy(&check_out.stderr),
                );
                manifest_blocks_checked += 1;
            }
        }
    }

    assert!(
        readme_jsonc_checked >= 1,
        "expected README.md jsonc config block to be checked"
    );
    assert!(
        config_blocks_checked >= 3,
        "expected at least 3 config blocks checked, got {config_blocks_checked}"
    );
    assert!(
        manifest_blocks_checked >= 1,
        "expected at least 1 manifest block checked, got {manifest_blocks_checked}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_judge_model_enforces_account_auth_symlink_confinement() {
    use std::os::unix::fs::symlink;

    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("tests dir")
        .join(format!(
            "test-judge-bug157-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
    let pkg = root.join("pkg");
    let sub = root.join("sub");
    let cfg_dir = root.join("cfg");
    std::fs::create_dir_all(&pkg).expect("mkdir pkg");
    std::fs::create_dir_all(&sub).expect("mkdir sub");
    std::fs::create_dir_all(cfg_dir.join("accounts/escaped")).expect("mkdir escaped");
    std::fs::create_dir_all(cfg_dir.join("accounts/broken")).expect("mkdir broken");
    let outside_auth = root.join("outside-auth.json");
    std::fs::write(
        &outside_auth,
        json!({"provider": "openai-responses", "api_key": "sk-outside"}).to_string(),
    )
    .expect("write outside auth");
    symlink(&outside_auth, cfg_dir.join("accounts/escaped/auth.json")).expect("symlink escaped");
    symlink(
        root.join("missing-auth.json"),
        cfg_dir.join("accounts/broken/auth.json"),
    )
    .expect("symlink broken");

    std::fs::write(pkg.join("brief.md"), "Brief.\n").expect("write brief");
    std::fs::write(sub.join("answer"), "1\n").expect("write answer");
    std::fs::write(
        pkg.join("manifest.json"),
        json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "sandbox": "bwrap",
                "command": r#"echo '{"status":"valid","score":1}'"#,
                "time_limit_seconds": 30,
                "memory_bytes": 134217728,
            },
        })
        .to_string(),
    )
    .expect("write manifest");

    let esc_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .args([
            "test-judge",
            pkg.to_str().expect("utf8"),
            sub.to_str().expect("utf8"),
            "--model",
            "openai:gpt-5:escaped",
        ])
        .output()
        .expect("run test-judge with escaping symlink auth");
    assert_eq!(
        esc_out.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&esc_out.stdout),
        String::from_utf8_lossy(&esc_out.stderr)
    );
    let esc_err = String::from_utf8_lossy(&esc_out.stderr);
    assert!(
        esc_err.contains("symlink") && esc_err.contains("outside"),
        "expected symlink confinement error, got: {esc_err}"
    );

    let broken_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .args([
            "test-judge",
            pkg.to_str().expect("utf8"),
            sub.to_str().expect("utf8"),
            "--model",
            "openai:gpt-5:broken",
        ])
        .output()
        .expect("run test-judge with broken symlink auth");
    assert_eq!(broken_out.status.code(), Some(1));
    let broken_err = String::from_utf8_lossy(&broken_out.stderr);
    assert!(
        broken_err.contains("broken symlink"),
        "expected broken symlink error, got: {broken_err}"
    );

    let outside_dir = root.join("outside-acct-dir");
    std::fs::create_dir_all(&outside_dir).expect("mkdir outside acct dir");
    std::fs::write(
        outside_dir.join("auth.json"),
        json!({"provider": "openai-responses", "api_key": "sk-outside-dir"}).to_string(),
    )
    .expect("write outside dir auth");
    symlink(&outside_dir, cfg_dir.join("accounts/symdir")).expect("symlink account dir");

    let symdir_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .args([
            "test-judge",
            pkg.to_str().expect("utf8"),
            sub.to_str().expect("utf8"),
            "--model",
            "openai:gpt-5:symdir",
        ])
        .output()
        .expect("run test-judge with symlinked account dir");
    assert_eq!(
        symdir_out.status.code(),
        Some(1),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&symdir_out.stdout),
        String::from_utf8_lossy(&symdir_out.stderr)
    );
    let symdir_err = String::from_utf8_lossy(&symdir_out.stderr);
    assert!(
        symdir_err.contains("symdir") && symdir_err.contains("is not a directory"),
        "expected symlinked account dir rejection, got: {symdir_err}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_judge_blind_catalog_submission_isolated_from_baseline() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("tests dir")
        .join(format!(
            "test-judge-bug090-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
    let pkg = root.join("pkg");
    let sub = root.join("sub");
    std::fs::create_dir_all(pkg.join("baseline")).expect("mkdir baseline");
    std::fs::create_dir_all(pkg.join("roles")).expect("mkdir roles");
    std::fs::create_dir_all(&sub).expect("mkdir sub");
    std::fs::write(pkg.join("brief.md"), "Catalog brief.\n").expect("write brief");
    std::fs::write(pkg.join("roles/blind-worker.md"), "Blind worker.\n").expect("write role");
    std::fs::write(pkg.join("roles/observer.md"), "Observer.\n").expect("write role");
    std::fs::write(pkg.join("baseline/answer"), "shared/key\n").expect("write baseline");
    std::fs::write(sub.join("answer"), "shared/key\n").expect("write sub");
    std::fs::write(
        pkg.join("manifest.json"),
        json!({
            "roles": {
                "blind-worker": "blind",
                "observer": "observe",
            },
            "objective": { "kind": "catalog" },
            "judge": {
                "sandbox": "none",
                "command": r#"k=$(cat answer); printf '{"status":"valid","key":"%s","feedback":"ok"}\n' "$k""#,
                "time_limit_seconds": 30,
                "memory_bytes": 134217728,
            },
        })
        .to_string(),
    )
    .expect("write manifest");

    let blind_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args([
            "test-judge",
            pkg.to_str().expect("utf8"),
            sub.to_str().expect("utf8"),
            "--json",
        ])
        .output()
        .expect("test-judge blind catalog");
    assert_eq!(
        blind_out.status.code(),
        Some(0),
        "blind role must not collide with baseline R-0: stdout={} stderr={}",
        String::from_utf8_lossy(&blind_out.stdout),
        String::from_utf8_lossy(&blind_out.stderr)
    );
    let blind_json: Value = serde_json::from_slice(&blind_out.stdout).expect("parse blind json");
    assert_eq!(blind_json["valid"], true);
    assert_eq!(blind_json["key"], "shared/key");

    let obs_out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args([
            "test-judge",
            pkg.to_str().expect("utf8"),
            sub.to_str().expect("utf8"),
            "--role",
            "observer",
            "--json",
        ])
        .output()
        .expect("test-judge observe catalog");
    assert_eq!(obs_out.status.code(), Some(1));
    let obs_json: Value = serde_json::from_slice(&obs_out.stdout).expect("parse obs json");
    assert_eq!(obs_json["status"], "invalid");
    assert_eq!(obs_json["code"], "duplicate_key");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn test_judge_sandbox_none_skips_bwrap_package_mask_checks() {
    use std::os::unix::fs::symlink;

    let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .expect("tests dir")
        .join(format!(
            "test-judge-bug089-{}-{}",
            std::process::id(),
            DIRECTORIES.fetch_add(1, Ordering::Relaxed)
        ));
    let pkg = root.join("pkg");
    let fake_git = root.join("external-git");
    std::fs::create_dir_all(pkg.join("baseline")).expect("mkdir baseline");
    std::fs::create_dir_all(&fake_git).expect("mkdir fake git");
    symlink(&fake_git, pkg.join(".git")).expect("symlink .git");
    std::fs::write(pkg.join("brief.md"), "Brief.\n").expect("write brief");
    std::fs::write(pkg.join("baseline/answer"), "1\n").expect("write baseline");
    std::fs::write(
        pkg.join("manifest.json"),
        json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "sandbox": "none",
                "command": r#"echo '{"status":"valid","score":1,"feedback":"ok"}'"#,
                "time_limit_seconds": 30,
                "memory_bytes": 134217728,
            },
        })
        .to_string(),
    )
    .expect("write manifest");

    let out = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .args(["test-judge", pkg.to_str().expect("utf8"), "--json"])
        .output()
        .expect("test-judge sandbox none with symlinked .git");
    assert_eq!(
        out.status.code(),
        Some(0),
        "sandbox=none must not reject bwrap-only .git symlink: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).expect("parse json");
    assert_eq!(val["valid"], true);
    let _ = std::fs::remove_dir_all(&root);
}
