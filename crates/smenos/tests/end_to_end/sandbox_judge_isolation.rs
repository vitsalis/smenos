use super::*;

#[test]
fn under_bwrap_agent_cannot_read_package_judge_files_while_bwrap_judge_stages_still_run() {
    let dir_swarm = Swarm::new(&[
        r#"
touch inspected_initial
await test -e "$PACKAGE/dynamic-public.txt"
python3 - <<'PY'
import json, pathlib, subprocess

pkg = pathlib.Path("/package")
asset = (pkg / "assets" / "reference.txt").read_text()
ref_link = (pkg / "docs" / "ref_link").read_text()
dynamic_public = (pkg / "dynamic-public.txt").read_text()
live_config = (pkg / "live-config.txt").read_text()
val_out = subprocess.check_output(["sh", str(pkg / "validator.sh")], text=True)

def read_attempt(p):
    try:
        return p.read_text()
    except OSError as exc:
        return f"ERR:{exc.errno}"

def write_attempt(p):
    try:
        p.write_text("forged")
        return "WRITTEN"
    except OSError:
        return "BLOCKED"

judge_entries = sorted(p.name for p in (pkg / "judge").iterdir()) if (pkg / "judge").is_dir() else ["NOT_DIR"]
report = {
    "asset": asset,
    "ref_link": ref_link,
    "dynamic_public": dynamic_public,
    "live_config": live_config,
    "validator": val_out,
    "manifest_json": read_attempt(pkg / "manifest.json"),
    "judge_entries": judge_entries,
    "rubric": read_attempt(pkg / "judge" / "rubric.txt"),
    "judge_sh": read_attempt(pkg / "judge" / "judge.sh"),
    "write_pkg": write_attempt(pkg / "forged"),
}
pathlib.Path("report.json").write_text(json.dumps(report))
PY
echo "hold_first 4" > answer
n=$(submit answer)
await judged "$n"
exit 1"#,
        r#"
await test -e "$PACKAGE/sub1-in-judge"
echo "3" > answer
n=$(submit answer)
await judged "$n"
exit 1"#,
    ])
    .with("sandbox", json!("bwrap"))
    .judge_concurrency(2);

    let pub_dir = dir_swarm.package.join("public");
    std::fs::create_dir_all(pub_dir.join("assets")).expect("create public/assets");
    std::fs::write(pub_dir.join("assets/reference.txt"), "public-reference\n")
        .expect("write reference");
    std::fs::write(pub_dir.join("live-config.txt"), "v1\n").expect("write live-config");
    std::fs::create_dir_all(pub_dir.join("docs")).expect("create public/docs");
    std::os::unix::fs::symlink("../assets/reference.txt", pub_dir.join("docs/ref_link"))
        .expect("symlink ref_link");
    std::fs::write(
        pub_dir.join("validator.sh"),
        "#!/bin/sh\necho validator-ok\n",
    )
    .expect("write validator");

    std::fs::create_dir_all(dir_swarm.package.join("judge")).expect("create judge dir");
    std::fs::write(
        dir_swarm.package.join("judge/rubric.txt"),
        "TOP_SECRET_RUBRIC\n",
    )
    .expect("write rubric");
    std::fs::hard_link(
        dir_swarm.package.join("judge/rubric.txt"),
        dir_swarm.package.join("judge/rubric-internal-hardlink.txt"),
    )
    .expect("internal hardlink inside judge dir is allowed");
    std::os::unix::fs::symlink(
        "rubric.txt",
        dir_swarm.package.join("judge/rubric-internal-symlink.txt"),
    )
    .expect("internal symlink inside judge dir is allowed");
    std::fs::create_dir_all(dir_swarm.package.join("referee")).expect("create referee dir");
    std::fs::write(
        dir_swarm.package.join("referee/secret.txt"),
        "REFEREE_SECRET\n",
    )
    .expect("write referee secret");
    std::fs::write(
        dir_swarm.package.join("judge/judge.sh"),
        r#"#!/bin/sh
set -eu
rubric=$(cat "$PACKAGE/judge/rubric.txt")
[ "$rubric" = "TOP_SECRET_RUBRIC" ]
[ ! -s "$PACKAGE/manifest.json" ]
[ ! -e "$PACKAGE/referee/secret.txt" ]
raw=$(cat answer)
case "$raw" in
hold_first\ *)
    val=${raw#hold_first }
    printf '{"status":"valid","score":%s,"feedback":"judged"}\n' "$val"
    ;;
*)
    printf '{"status":"valid","score":%s,"feedback":"judged"}\n' "$raw"
    ;;
esac
"#,
    )
    .expect("write judge.sh");
    let dir_swarm = dir_swarm.judge_json(json!({
        "sandbox": "bwrap",
        "command": "sh \"$PACKAGE/judge/judge.sh\"",
        "objective": {
            "kind": "single-direction",
            "direction": "lower",
        },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));

    let mut dchild = dir_swarm.spawn();
    wait_for("agent 1 started in bwrap", || {
        dir_swarm.work(1, "inspected_initial").exists()
    });
    std::fs::write(pub_dir.join("live-config.txt.tmp"), "v2-atomic\n")
        .expect("stage atomic replacement");
    std::fs::rename(
        pub_dir.join("live-config.txt.tmp"),
        pub_dir.join("live-config.txt"),
    )
    .expect("atomically replace public file");
    std::fs::write(pub_dir.join("dynamic-public.txt"), "created-after-spawn\n")
        .expect("create dynamic public file");
    wait_for("agent 1 submitted first", || {
        dir_swarm.events_named("submission").len() == 1
    });
    std::fs::write(pub_dir.join("sub1-in-judge"), "").expect("signal agent 2");
    let dstatus = exited(&mut dchild);
    assert!(dstatus.success());
    dir_swarm.wait_end("agents_ended");

    let dir_report: Value =
        serde_json::from_str(&read(&dir_swarm.work(1, "report.json"))).expect("dir report");
    assert_eq!(dir_report["asset"], "public-reference\n");
    assert_eq!(dir_report["ref_link"], "public-reference\n");
    assert_eq!(dir_report["dynamic_public"], "created-after-spawn\n");
    assert_eq!(dir_report["live_config"], "v2-atomic\n");
    assert_eq!(dir_report["validator"], "validator-ok\n");
    assert_eq!(dir_report["judge_entries"], json!(["NOT_DIR"]));
    for hidden_key in ["manifest_json", "rubric", "judge_sh"] {
        let attempt = dir_report[hidden_key].as_str().expect(hidden_key);
        assert!(attempt.starts_with("ERR:"), "{hidden_key}: {attempt}");
    }
    assert_eq!(dir_report["write_pkg"], "BLOCKED");
    assert_eq!(dir_swarm.result("1", 1)["verdict"], "valid");
    assert_eq!(dir_swarm.result("1", 1)["measure"], 4.0);
    assert_eq!(dir_swarm.result("2", 2)["verdict"], "valid");
    assert_eq!(dir_swarm.result("2", 2)["measure"], 3.0);

    let no_pub = Swarm::new(&[r#"
ls -A /package > pkg_entries
exit 1"#])
    .with("sandbox", json!("bwrap"));
    std::fs::remove_dir_all(no_pub.package.join("public")).expect("remove public");
    no_pub.ended_failed("agents_ended");
    assert_eq!(read(&no_pub.work(1, "pkg_entries")), "");

    let sym_public = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    std::fs::remove_dir_all(sym_public.package.join("public")).expect("remove public");
    std::fs::create_dir_all(sym_public.package.join(".pub-impl")).expect("create .pub-impl");
    std::os::unix::fs::symlink(".pub-impl", sym_public.package.join("public"))
        .expect("symlink public");
    let sym_public_err = sym_public.refused();
    assert!(sym_public_err.contains("symlink"), "{sym_public_err}");
    assert!(!sym_public.run.join("journal.jsonl").exists());

    let sym_manifest = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    std::fs::copy(
        sym_manifest.package.join("manifest.json"),
        sym_manifest.root.join("external-manifest.json"),
    )
    .expect("copy external-manifest.json");
    std::fs::remove_file(sym_manifest.package.join("manifest.json")).expect("remove manifest.json");
    std::os::unix::fs::symlink(
        "../external-manifest.json",
        sym_manifest.package.join("manifest.json"),
    )
    .expect("symlink manifest.json");
    let sym_manifest_err = sym_manifest.refused();
    assert!(
        sym_manifest_err.contains("symlink") || sym_manifest_err.contains("not a regular file"),
        "{sym_manifest_err}"
    );
    assert!(!sym_manifest.run.join("journal.jsonl").exists());

    let hardlink_dir = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    std::fs::create_dir_all(hardlink_dir.package.join("judge/nested"))
        .expect("create judge/nested");
    std::fs::write(
        hardlink_dir.package.join("judge/nested/secret.txt"),
        "SECRET\n",
    )
    .expect("write judge/nested/secret.txt");
    std::fs::create_dir_all(hardlink_dir.package.join("public/docs")).expect("create public/docs");
    std::fs::hard_link(
        hardlink_dir.package.join("judge/nested/secret.txt"),
        hardlink_dir.package.join("public/docs/leaked.txt"),
    )
    .expect("hardlink judge secret into public/docs");
    let hardlink_dir_err = hardlink_dir.refused();
    assert!(hardlink_dir_err.contains("hardlink"), "{hardlink_dir_err}");
    assert!(!hardlink_dir.run.join("journal.jsonl").exists());

    let inner_escape = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    std::fs::create_dir_all(inner_escape.package.join("judge")).expect("create judge");
    std::fs::write(inner_escape.package.join("judge/secret.txt"), "SECRET\n")
        .expect("write judge/secret.txt");
    std::os::unix::fs::symlink(
        "../judge/secret.txt",
        inner_escape.package.join("public/escape.txt"),
    )
    .expect("symlink public/escape.txt");
    let inner_escape_err = inner_escape.refused();
    assert!(inner_escape_err.contains("symlink"), "{inner_escape_err}");
    assert!(!inner_escape.run.join("journal.jsonl").exists());

    let broken_inner = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    std::os::unix::fs::symlink(
        "/nonexistent/public-target",
        broken_inner.package.join("public/dangling.txt"),
    )
    .expect("symlink public/dangling.txt");
    let broken_inner_err = broken_inner.refused();
    assert!(
        broken_inner_err.contains("broken symlink"),
        "{broken_inner_err}"
    );
    assert!(!broken_inner.run.join("journal.jsonl").exists());

    let run_in_pkg = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    let nested_run = run_in_pkg.package.join("nested-run");
    std::fs::create_dir_all(&nested_run).expect("create nested-run");
    std::fs::write(
        nested_run.join("config.json"),
        run_in_pkg.config.to_string(),
    )
    .expect("write nested-run config");
    let run_in_pkg_out = swarm_command()
        .arg("run")
        .arg(&nested_run)
        .stdin(Stdio::null())
        .output()
        .expect("run swarm on nested-run");
    assert_eq!(run_in_pkg_out.status.code(), Some(1));
    let run_in_pkg_err = String::from_utf8_lossy(&run_in_pkg_out.stderr);
    assert!(
        run_in_pkg_err.contains("overlap; place the run directory outside the package directory"),
        "{run_in_pkg_err}"
    );
    assert!(!nested_run.join("journal.jsonl").exists());

    let mut pkg_in_run = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    let nested_pkg = pkg_in_run.run.join("nested-pkg");
    std::fs::create_dir_all(&nested_pkg).expect("create nested-pkg");
    std::fs::write(nested_pkg.join("brief.md"), PROBLEM).expect("write nested brief.md");
    std::fs::copy(
        pkg_in_run.package.join("manifest.json"),
        nested_pkg.join("manifest.json"),
    )
    .expect("copy nested manifest.json");
    pkg_in_run.config["package"] = json!(nested_pkg);
    let pkg_in_run_err = pkg_in_run.refused();
    assert!(
        pkg_in_run_err.contains("overlap; place the run directory outside the package directory"),
        "{pkg_in_run_err}"
    );
    assert!(!pkg_in_run.run.join("journal.jsonl").exists());

    let run_in_outer_bwrap = |root: &Path,
                              extra_mounts: &[(&str, &Path, &str)],
                              extra_envs: &[(&str, &str)],
                              run_arg: &Path| {
        let swarm_exe = Path::new(env!("CARGO_BIN_EXE_smenos"))
            .canonicalize()
            .expect("smenos exe");
        let inherited_path = std::env::var_os("PATH").unwrap_or_default();
        let resolved_path = std::env::join_paths(
            std::env::split_paths(&inherited_path)
                .filter_map(|entry| std::fs::canonicalize(entry).ok()),
        )
        .expect("join canonical PATH");
        let mut cmd = Command::new("bwrap");
        cmd.env("PATH", resolved_path);
        cmd.env_remove("SMENOS_TEST_AGENT_PROGRAM");
        for &(k, v) in extra_envs {
            cmd.env(k, v);
        }
        for dir in ["/usr", "/etc", "/nix/store", "/run/systemd/resolve"] {
            if Path::new(dir).is_dir() {
                cmd.args(["--ro-bind", dir, dir]);
            }
        }
        for link in ["/bin", "/sbin", "/lib", "/lib64", "/lib32"] {
            let p = Path::new(link);
            if let Ok(meta) = std::fs::symlink_metadata(p) {
                if meta.file_type().is_symlink() {
                    let target = std::fs::read_link(p).expect("read system link");
                    cmd.arg("--symlink").arg(target).arg(p);
                } else if meta.is_dir() {
                    cmd.arg("--ro-bind").arg(p).arg(p);
                }
            }
        }
        cmd.args(["--dev", "/dev", "--proc", "/proc"])
            .arg("--ro-bind")
            .arg(&swarm_exe)
            .arg(&swarm_exe)
            .arg("--bind")
            .arg(root)
            .arg(root);
        for (flag, src, dst) in extra_mounts {
            cmd.arg(flag).arg(src).arg(dst);
        }
        let out = cmd
            .arg("--")
            .arg(&swarm_exe)
            .arg("run")
            .arg(run_arg)
            .stdin(Stdio::null())
            .output()
            .expect("run swarm inside outer bwrap");
        assert_eq!(
            out.status.code(),
            Some(1),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stderr).into_owned()
    };

    let sys_pkg = Swarm::new(&["exit 1"])
        .with("sandbox", json!("bwrap"))
        .with("package", json!("/etc"));
    sys_pkg.config_write();
    let sys_pkg_err = run_in_outer_bwrap(
        &sys_pkg.root,
        &[("--ro-bind", &sys_pkg.package, "/etc")],
        &[],
        &sys_pkg.run,
    );
    assert!(
        sys_pkg_err
            .contains("package /etc overlaps a system directory that bwrap mounts read-only"),
        "{sys_pkg_err}"
    );
    assert!(!sys_pkg.run.join("journal.jsonl").exists());

    let pkg_prog = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    pkg_prog.config_write();
    let agent_sh = pkg_prog.root.join("agent.sh");
    let pkg_prog_err = run_in_outer_bwrap(
        &pkg_prog.root,
        &[("--ro-bind", &agent_sh, "/package/agent.sh")],
        &[("SMENOS_TEST_AGENT_PROGRAM", "/package/agent.sh")],
        &pkg_prog.run,
    );
    assert!(
        pkg_prog_err.contains(
            "SMENOS_TEST_AGENT_PROGRAM /package/agent.sh is inside /package, which bwrap mounts for the problem package"
        ),
        "{pkg_prog_err}"
    );
    assert!(!pkg_prog.run.join("journal.jsonl").exists());

    let pkg_run = Swarm::new(&["exit 1"]).with("sandbox", json!("bwrap"));
    pkg_run.config_write();
    let pkg_run_err = run_in_outer_bwrap(
        &pkg_run.root,
        &[("--bind", &pkg_run.run, "/package/run")],
        &[],
        Path::new("/package/run"),
    );
    assert!(
        pkg_run_err.contains(
            "/package/run is inside /package, which bwrap mounts for the problem package"
        ),
        "{pkg_run_err}"
    );
    assert!(!pkg_run.run.join("journal.jsonl").exists());
}

#[test]
fn bwrap_proxy_redacts_host_paths_and_rejects_cross_provider_credentials() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    let mismatch_swarm = Swarm::new(&["exit 0"])
        .with("provider", json!("anthropic"))
        .with("model", json!("claude-opus-4-6"))
        .with("max_output_tokens", json!(4096))
        .with("sandbox", json!("bwrap"));
    mismatch_swarm.add_account(
        "anthropic",
        &json!({"provider": "openai-responses", "api_key": "sk-oai-wrong-slot"}).to_string(),
    );
    let mismatch_err = mismatch_swarm.refused();
    assert!(
        mismatch_err.contains("openai-responses") && mismatch_err.contains("anthropic"),
        "{mismatch_err}"
    );
    assert!(
        !mismatch_swarm.run.join("journal.jsonl").exists(),
        "preflight auth refusal must not create journal.jsonl"
    );

    let expired_swarm = Swarm::new(&["exit 0"]).with("sandbox", json!("bwrap"));
    expired_swarm.add_account(
        "openai",
        &json!({"provider": "openai-responses", "api_key": "sk-exp", "expires_at": 1}).to_string(),
    );
    let expired_err = expired_swarm.refused();
    assert!(expired_err.contains("expired"), "{expired_err}");
    assert!(!expired_swarm.run.join("journal.jsonl").exists());

    let bad_schema_swarm = Swarm::new(&["exit 0"]).with("sandbox", json!("bwrap"));
    bad_schema_swarm.add_account("openai", "not json at all");
    let schema_err = bad_schema_swarm.refused();
    assert!(schema_err.contains("JSON object"), "{schema_err}");
    assert!(!bad_schema_swarm.run.join("journal.jsonl").exists());

    let jp_mismatch = Swarm::new(&["exit 0"]).judge_json(json!({
        "sandbox": "bwrap",
        "command": JUDGE,
        "objective": { "kind": "single-direction", "direction": "lower" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    jp_mismatch.add_account(
        "jp-oai",
        &json!({"provider": "openai-responses", "api_key": "sk-oai-jp"}).to_string(),
    );
    let jp_mismatch = jp_mismatch
        .with(
            "judge_model",
            json!({
                "provider": "openrouter",
                "model": "openai/gpt-5",
                "api_base": "http://127.0.0.1:9/v1",
                "account": "jp-oai",
            }),
        )
        .with("judge_budget_dollars", json!(5.0));
    let jp_err = jp_mismatch.refused();
    assert!(
        jp_err.contains("judge_model")
            && jp_err.contains("openai-responses")
            && jp_err.contains("openrouter"),
        "{jp_err}"
    );
    assert!(!jp_mismatch.run.join("journal.jsonl").exists());

    let upstream_hits = Arc::new(AtomicUsize::new(0));
    let upstream_hits_bg = Arc::clone(&upstream_hits);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock upstream");
    let port = listener.local_addr().expect("addr").port();
    let seen_tokens = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen_tokens);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_length = 0_usize;
            let mut auth_val = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((name, val)) = trimmed.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        content_length = val.trim().parse().unwrap_or(0);
                    } else if name.eq_ignore_ascii_case("authorization") {
                        auth_val = val.trim().to_owned();
                    }
                }
            }
            if content_length > 0 {
                let mut discard = vec![0_u8; content_length];
                let _ = reader.read_exact(&mut discard);
            }
            upstream_hits_bg.fetch_add(1, Ordering::SeqCst);
            seen_bg.lock().expect("lock").push(auth_val);
            let body = "{}";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let mut writer = stream;
            let _ = writer.write_all(resp.as_bytes());
            let _ = writer.flush();
        }
    });

    let agent_script = r#"
python3 - <<'PY'
import json, os, socket, time

def hit_proxy():
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.settimeout(5.0)
    s.connect("/run/smenos-proxy.sock")
    s.sendall(b"POST /responses HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
    chunks = []
    while True:
        data = s.recv(4096)
        if not data:
            break
        chunks.append(data)
    s.close()
    return b"".join(chunks).decode("utf-8", "replace")

def wait_file(path):
    while not os.path.exists(path):
        time.sleep(0.02)

open("stage1_ready", "w").close()
wait_file("go_stage1")
r_bad_schema = hit_proxy()

open("stage2_ready", "w").close()
wait_file("go_stage2")
r_bad_provider = hit_proxy()

open("stage3_ready", "w").close()
wait_file("go_stage3")
r_missing = hit_proxy()

with open("proxy_redaction.json", "w") as f:
    json.dump({
        "bad_schema": r_bad_schema,
        "bad_provider": r_bad_provider,
        "missing": r_missing,
    }, f)
PY
echo 1 > answer
submit answer >/dev/null
await judged 1
idle
"#;

    let mut swarm = Swarm::new(&[agent_script])
        .with("sandbox", json!("bwrap"))
        .with("api_base", json!(format!("http://127.0.0.1:{port}/v1")));
    let cfg_dir = swarm.root.join("smenos-config");
    std::fs::create_dir_all(cfg_dir.join("accounts/oai-good")).expect("mkdir oai-good");
    let good_auth_path = cfg_dir.join("accounts/oai-good/auth.json");
    std::fs::write(
        &good_auth_path,
        json!({"provider": "openai-responses", "api_key": "sk-oai-good"}).to_string(),
    )
    .expect("write oai-good");
    std::fs::create_dir_all(cfg_dir.join("accounts/ant-wrong")).expect("mkdir ant-wrong");
    std::fs::write(
        cfg_dir.join("accounts/ant-wrong/auth.json"),
        json!({"provider": "anthropic", "api_key": "sk-ant-wrong"}).to_string(),
    )
    .expect("write ant-wrong");
    swarm
        .config
        .as_object_mut()
        .expect("cfg obj")
        .remove("auth_file");
    swarm = swarm.with("account", json!("oai-good"));

    let child = swarm.spawn();
    wait_for("stage1_ready", || swarm.work(1, "stage1_ready").exists());

    let live_replace_bad = Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", &cfg_dir)
        .current_dir(&swarm.root)
        .args(["replace", "./run", "1", "--account", "ant-wrong"])
        .output()
        .expect("live replace wrong provider");
    assert_eq!(live_replace_bad.status.code(), Some(1));
    let replace_err = String::from_utf8_lossy(&live_replace_bad.stderr);
    assert!(
        replace_err.contains("anthropic") && replace_err.contains("openai-responses"),
        "{replace_err}"
    );

    std::fs::write(
        &good_auth_path,
        json!({"provider": "openai-responses", "api_key": "bad key with spaces"}).to_string(),
    )
    .expect("corrupt auth schema");
    std::fs::write(swarm.work(1, "go_stage1"), "").expect("go stage1");
    wait_for("stage2_ready", || swarm.work(1, "stage2_ready").exists());

    std::fs::write(
        &good_auth_path,
        json!({"provider": "anthropic", "api_key": "sk-ant-mutated"}).to_string(),
    )
    .expect("mutate auth provider");
    std::fs::write(swarm.work(1, "go_stage2"), "").expect("go stage2");
    wait_for("stage3_ready", || swarm.work(1, "stage3_ready").exists());

    std::fs::remove_file(&good_auth_path).expect("remove auth file");
    std::fs::write(swarm.work(1, "go_stage3"), "").expect("go stage3");

    wait_for("proxy_redaction.json written and judged", || {
        swarm.work(1, "proxy_redaction.json").exists()
            && swarm.run.join("results/1/1.json").exists()
    });

    let stop_out = swarm.command("stop").output().expect("stop swarm");
    assert!(stop_out.status.success());
    let _ = finished(child);

    assert_eq!(
        upstream_hits.load(Ordering::SeqCst),
        0,
        "proxy must reject bad/mismatched credentials before contacting upstream"
    );

    let report: Value =
        serde_json::from_str(&read(&swarm.work(1, "proxy_redaction.json"))).expect("report");
    let root_str = swarm.root.display().to_string();
    let cfg_str = cfg_dir.display().to_string();
    let auth_str = good_auth_path.display().to_string();
    for key in ["bad_schema", "bad_provider", "missing"] {
        let resp = report[key].as_str().expect("response string");
        assert!(
            resp.starts_with("HTTP/1.1 401 Unauthorized"),
            "{key}: {resp}"
        );
        assert!(
            resp.contains("X-Smenos-Proxy-Error: fatal"),
            "{key}: {resp}"
        );
        for forbidden in [
            root_str.as_str(),
            cfg_str.as_str(),
            auth_str.as_str(),
            "/home/",
        ] {
            assert!(
                !resp.contains(forbidden),
                "host path {forbidden:?} leaked in proxy {key} response: {resp}"
            );
        }
    }
    let bad_prov = report["bad_provider"].as_str().expect("bad_provider");
    assert!(
        bad_prov.contains("anthropic") && bad_prov.contains("openai-responses"),
        "{bad_prov}"
    );
}

#[test]
fn fast_fail_401_404_single_line_errors_stop_preserves_output_and_status_formatting() {
    for (status_code, pretty_body, expected_snippet) in [
        (
            401_u16,
            "{\n  \"error\": {\n    \"message\": \"invalid api key\"\n  }\n}",
            "invalid api key",
        ),
        (
            403_u16,
            "{\n  \"error\": {\n    \"message\": \"forbidden org\"\n  }\n}",
            "forbidden org",
        ),
        (
            404_u16,
            "{\n  \"error\": {\n    \"message\": \"model not found\"\n  }\n}",
            "model not found",
        ),
    ] {
        let body_owned = pretty_body.to_owned();
        let (port, seen) = spawn_mock_model_server(move |_, _| {
            (status_code, "application/json", body_owned.clone())
        });
        let swarm = configure_real_agent(Swarm::new(&["exit 1"]), port)
            .with_continue_wait(Some(60))
            .with("minutes", json!(1.0));
        write_valid_openai_auth(&swarm);

        let output = swarm.finish();
        assert_eq!(
            output.status.code(),
            Some(1),
            "total turn-0 failure on {status_code} must exit 1; stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(expected_snippet),
            "stderr should report failure reason for {status_code}: {stderr}"
        );
        assert_eq!(
            seen.lock().expect("lock seen").len(),
            1,
            "status {status_code} must fail fast without retrying/restarting"
        );
        assert_eq!(swarm.events_named("agent_start").len(), 1);
        let exits = swarm.events_named("agent_exit");
        assert_eq!(exits.len(), 1);
        assert_eq!(exits[0]["then"], "ended");
        let last_line = exits[0]["output_last_line"]
            .as_str()
            .expect("output_last_line");
        assert!(
            last_line.contains(expected_snippet) && !last_line.contains('\n'),
            "expected collapsed single-line error, got {last_line:?}"
        );
        let st = swarm.status();
        assert!(
            st.contains(expected_snippet),
            "status must show collapsed error message instead of '}}': {st}"
        );

        let stop_ended = swarm.command("stop").output().expect("stop ended run");
        assert_eq!(stop_ended.status.code(), Some(1));
        let stop_err = String::from_utf8_lossy(&stop_ended.stderr);
        assert!(
            stop_err.contains(&format!(
                "smenos: run {} has already ended (agents_ended)",
                swarm.run.display()
            )),
            "{stop_err}"
        );
        assert!(!stop_err.contains("smenos continue"), "{stop_err}");
    }

    let pending_swarm = Swarm::new(&["echo fatal-crash-reason >&2; exit 1", "idle"])
        .allow_restarts()
        .with_continue_wait(Some(60));
    let child = pending_swarm.spawn();
    wait_for("agent 1 in PendingRestart", || {
        pending_swarm.run.join("control.sock").exists()
            && pending_swarm
                .events_named("agent_exit")
                .iter()
                .any(|ev| ev["agent"] == 1 && ev["then"] == "restart")
    });
    let stop_out = pending_swarm
        .command("stop")
        .output()
        .expect("stop pending");
    assert!(stop_out.status.success());
    let _ = finished(child);
    let stopped_status = pending_swarm.status();
    assert!(
        stopped_status.contains(
            "1\t-\tmodel-under-test\tstopped\t1\t$0.00\t0\t0\t-\t-\t\"fatal-crash-reason\"\n"
        ),
        "stopped PendingRestart agent must preserve its last failure message: {stopped_status}"
    );

    let fmt_swarm = Swarm::new(&[r#"
echo 1 > answer
n=$(submit answer) || exit 2
await judged "$n"
exit 1
"#])
    .judge_json(json!({
        "sandbox": "none",
        "command": r#"echo '{"status":"valid","score":1.7976931348623157e+308,"feedback":"huge"}'"#,
        "objective": { "kind": "single-direction", "direction": "higher" },
        "time_limit_seconds": 30,
        "memory_bytes": 67108864,
    }));
    fmt_swarm.ended("agents_ended");
    let mut journal_text = read(&fmt_swarm.run.join("journal.jsonl")).replace(
        r#""event":"result","#,
        r#""event":"result","judge_spend_dollars":0.0023,"#,
    );
    let ref_ev = json!({
        "event": "referee_check",
        "at": 1_700_000_000_u64,
        "agent": 1,
        "leg": 1,
        "trigger": "exit_zero",
        "plateau_score": 1,
        "diagnosis": "ok",
        "action": "keep",
        "input_tokens": 100,
        "cached_input_tokens": 0,
        "output_tokens": 50,
        "referee_spend_dollars": 0.0045,
    });
    journal_text.push_str(&format!("{ref_ev}\n"));
    std::fs::write(fmt_swarm.run.join("journal.jsonl"), journal_text).expect("append referee");
    let fmt_status = fmt_swarm.status();
    assert!(
        fmt_status.contains("judge_spend\t$0.0023\n"),
        "expected 4-decimal sub-cent judge_spend: {fmt_status}"
    );
    assert!(
        fmt_status.contains("referee_spend\t$0.0045\n"),
        "expected 4-decimal sub-cent referee_spend: {fmt_status}"
    );
    assert!(
        fmt_status.contains("1.797693e308"),
        "expected scientific notation for extreme float: {fmt_status}"
    );
    assert!(
        !fmt_status.contains("17976931348623157"),
        "must not print 309-digit expanded float: {fmt_status}"
    );
}
