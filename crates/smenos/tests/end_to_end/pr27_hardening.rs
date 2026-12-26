use super::*;
use std::os::unix::fs::symlink;

fn pr27_ws() -> Swarm {
    let swarm = Swarm::bare();
    swarm.add_api_key_account("openai", "openai-responses", "sk-pr27-fake-secret-canary");
    write_bytes(&swarm.package.join("brief.md"), b"Solve.\n");
    swarm
}

fn pr27_cmd(swarm: &Swarm) -> Command {
    let mut cmd = swarm.base_command();
    cmd.env("GH_TOKEN", "ghp_CANARY_HOST_ENV_SECRET")
        .env("OPENAI_API_KEY", "sk_CANARY_HOST_ENV_OPENAI")
        .stdin(Stdio::null());
    cmd
}

fn pr27_run_scripted(swarm: &Swarm, bodies: &[&str]) -> Output {
    let script_path = swarm.write_inotify_script(bodies, true);
    pr27_cmd(swarm)
        .arg("run")
        .arg(&swarm.run)
        .env("SMENOS_TEST_AGENT_PROGRAM", &script_path)
        .output()
        .expect("smenos run")
}

#[test]
fn check_validation_and_test_judge_baseline_dedup() {
    let ws = pr27_ws();
    write_bytes(&ws.package.join("baseline/rejected.json"), b"[]\n");
    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": { "command": "true", "sandbox": "none", "time_limit_seconds": 10, "memory_bytes": DEFAULT_MEMORY_BYTES }
        }),
    );
    let bad_base = pr27_cmd(&ws)
        .arg("check")
        .arg(&ws.package)
        .output()
        .expect("check baseline rejected.json");
    assert!(!bad_base.status.success());
    assert!(String::from_utf8_lossy(&bad_base.stderr).contains("rejected.json"));
    let _ = std::fs::remove_dir_all(ws.package.join("baseline"));

    std::fs::create_dir_all(ws.package.join("judge")).expect("mkdir judge");
    let outside = ws.root.join("outside.txt");
    write_bytes(&outside, b"secret\n");
    symlink(&outside, ws.package.join("judge/escape.txt")).expect("symlink escape");
    let bad_link = pr27_cmd(&ws)
        .arg("check")
        .arg(&ws.package)
        .output()
        .expect("check judge symlink");
    assert!(!bad_link.status.success());
    let _ = std::fs::remove_dir_all(ws.package.join("judge"));

    write_bytes(
        &ws.package.join("manifest.json"),
        br#"{"objective":{"kind":"pareto-frontier","metrics":{"a":"higher","a":"lower"}},"judge":{"command":"true","sandbox":"none","time_limit_seconds":10,"memory_bytes":67108864}}"#,
    );
    let dup_metric = pr27_cmd(&ws)
        .arg("check")
        .arg(&ws.package)
        .output()
        .expect("check dup metric");
    assert!(!dup_metric.status.success());
    assert!(String::from_utf8_lossy(&dup_metric.stderr).contains("duplicate metric key"));

    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": { "command": "true", "sandbox": "none", "time_limit_seconds": 10, "memory_bytes": DEFAULT_MEMORY_BYTES }
        }),
    );
    ws.write_config(&json!({
        "package": ws.package,
        "agents": 3,
        "model": "gpt-5",
        "minutes": 5.0,
        "leg_dollars": 0.1,
        "budget_dollars": 0.3,
        "stall_dollars": 0.3,
        "sandbox": "none",
        "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
    }));
    let money_ok = pr27_cmd(&ws)
        .arg("check")
        .arg(&ws.run)
        .output()
        .expect("check 3x0.1");
    assert!(
        money_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&money_ok.stderr)
    );

    ws.write_config(&json!({
        "package": ws.package,
        "agents": 1,
        "model": "gpt-5",
        "minutes": 5.0,
        "budget_dollars": 1.0,
        "agent_cpus": 0.005,
        "sandbox": "none",
        "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
    }));
    let bad_cpu = pr27_cmd(&ws)
        .arg("check")
        .arg(&ws.run)
        .output()
        .expect("check 0.005 cpu");
    assert!(!bad_cpu.status.success());

    let cat_ws = pr27_ws();
    write_bytes(&cat_ws.package.join("baseline/poc.txt"), b"k1\n");
    let cand = cat_ws.root.join("cand");
    write_bytes(&cand.join("poc.txt"), b"k1\n");
    write_json(
        &cat_ws.package.join("manifest.json"),
        &json!({
            "objective": { "kind": "catalog" },
            "judge": {
                "command": "k=$(tr -d '\\n' < poc.txt); printf '{\"status\":\"valid\",\"key\":\"%s\",\"feedback\":\"ok\"}\\n' \"$k\"",
                "sandbox": "none",
                "time_limit_seconds": 10,
                "memory_bytes": DEFAULT_MEMORY_BYTES
            }
        }),
    );
    let tj = pr27_cmd(&cat_ws)
        .arg("test-judge")
        .arg(&cat_ws.package)
        .arg(&cand)
        .arg("--json")
        .output()
        .expect("test-judge dup baseline");
    assert!(
        !tj.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&tj.stderr)
    );
    let tj_json: Value = serde_json::from_slice(&tj.stdout).unwrap_or_else(|err| {
        panic!(
            "parse tj json stderr={}: {err}",
            String::from_utf8_lossy(&tj.stderr)
        )
    });
    assert_eq!(tj_json["status"], "invalid");
    assert_eq!(tj_json["code"], "duplicate_key");
}

#[test]
fn host_shell_subshell_env_scrub_exit3_and_unread_stdin_timeout() {
    let ws = pr27_ws();
    let big_role = "r".repeat(262_144);
    let fifo = ws.root.join("hang.fifo");
    mkfifo(&fifo);
    let judge_cmd = format!(
        "sub=$(cat ans.txt); \
         if [ \"$sub\" = \"env\" ]; then \
           if [ -n \"${{SMENOS_PROXY_SOCKET:-}}\" ] || [ -n \"${{SMENOS_TEST_AGENT_PROGRAM:-}}\" ] || [ -n \"${{SMENOS_TEST_CONTINUE_WAIT_SECONDS:-}}\" ]; then exit 9; fi; \
           chk=$(printf 'subshell_ok'); \
           printf '{{\"status\":\"valid\",\"score\":1.0,\"feedback\":\"%s\"}}\\n' \"$chk\"; \
         elif [ \"$sub\" = \"hang\" ]; then \
           exec 3<>\"{}\"; read _ <&3; \
         fi",
        fifo.display()
    );
    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "roles": { big_role.clone(): "seed" },
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "command": judge_cmd,
                "sandbox": "none",
                "time_limit_seconds": 1,
                "memory_bytes": 134_217_728
            }
        }),
    );
    ws.write_config(&json!({
        "package": ws.package,
        "agents": [{ "role": big_role, "model": "gpt-5" }],
        "minutes": 5.0,
        "budget_dollars": 5.0,
        "sandbox": "none",
        "api_base": "http://127.0.0.1:9",
        "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
    }));
    let script_path = ws.write_inotify_script(
        &["printf 'env\\n' > ans.txt\n\
         n1=$(submit ans.txt)\n\
         await_judged \"$n1\"\n\
         printf 'hang\\n' > ans.txt\n\
         n2=$(submit ans.txt)\n\
         await_judged \"$n2\"\n\
         exit 1"],
        true,
    );
    let out = pr27_cmd(&ws)
        .arg("run")
        .arg(&ws.run)
        .env("SMENOS_TEST_AGENT_PROGRAM", &script_path)
        .env("SMENOS_PROXY_SOCKET", "/tmp/canary-proxy.sock")
        .output()
        .expect("smenos run");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events_dbg = ws.events();
    let r1 = read_json(&ws.run.join("results/1/1.json"));
    assert_eq!(r1["verdict"], "valid", "events={events_dbg:?}");
    assert_eq!(r1["feedback"], "subshell_ok", "r1={r1}");
    assert!(
        ws.run.join("results/1/2.json").exists(),
        "events={events_dbg:?}"
    );
    let r2 = read_json(&ws.run.join("results/1/2.json"));
    assert_eq!(r2["verdict"], "judge_fault");
    assert_eq!(r2["fault"], "judge_timeout");
}

#[test]
fn concurrent_forward_withdrawal_and_out_of_order_min_delta_non_regression() {
    let ws = pr27_ws();
    let gate1 = ws.root.join("gate1.fifo");
    let gate3 = ws.root.join("gate3.fifo");
    let s1_ready = ws.root.join("s1.ready");
    let s3_ready = ws.root.join("s3.ready");
    mkfifo(&gate1);
    mkfifo(&gate3);

    let judge_py = format!(
        r#"import json, pathlib, sys
inp = json.load(sys.stdin)
mode = pathlib.Path("mode.txt").read_text().strip()
if mode == "s1":
    pathlib.Path({s1:?}).write_text("ok")
    with open({g1:?}, "r") as f:
        f.read(1)
    print(json.dumps({{"status":"valid","score":9.0,"withdraws":[2],"feedback":"fwd"}}))
elif mode == "s2":
    print(json.dumps({{"status":"valid","score":11.0,"feedback":"s2"}}))
elif mode == "s3":
    pathlib.Path({s3:?}).write_text("ok")
    with open({g3:?}, "r") as f:
        f.read(1)
    print(json.dumps({{"status":"valid","score":14.0,"feedback":"s3"}}))
elif mode == "s4":
    print(json.dumps({{"status":"valid","score":15.0,"feedback":"s4"}}))
"#,
        s1 = s1_ready,
        g1 = gate1,
        s3 = s3_ready,
        g3 = gate3,
    );
    write_bytes(&ws.package.join("judge/j.py"), judge_py.as_bytes());
    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher", "min_delta": 2.0 },
            "judge": {
                "command": "python3 \"$PACKAGE/judge/j.py\"",
                "concurrency": 2,
                "sandbox": "none",
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728
            }
        }),
    );
    ws.write_config(&json!({
        "package": ws.package,
        "agents": 2,
        "model": "gpt-5",
        "minutes": 5.0,
        "budget_dollars": 10.0,
        "sandbox": "none",
        "api_base": "http://127.0.0.1:9",
        "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
    }));
    let wait_file = r#"wait_f() {
python3 - "$1" <<'PY'
import ctypes, os, sys
libc = ctypes.CDLL(None)
class TS(ctypes.Structure):
    _fields_ = [("s", ctypes.c_long), ("n", ctypes.c_long)]
ts = TS(0, 10_000_000)
for _ in range(3000):
    if os.path.exists(sys.argv[1]):
        sys.exit(0)
    libc.nanosleep(ctypes.byref(ts), None)
sys.exit(1)
PY
}
"#;
    let a1 = format!(
        "{wait_file}\n\
         printf 's1\\n' > mode.txt\n\
         n1=$(submit mode.txt)\n\
         await_judged \"$n1\"\n\
         printf 's3\\n' > mode.txt\n\
         n3=$(submit mode.txt)\n\
         await_judged \"$n3\"\n\
         exit 1"
    );
    let a2 = format!(
        "{wait_file}\n\
         wait_f {s1:?}\n\
         printf 's2\\n' > mode.txt\n\
         n2=$(submit mode.txt)\n\
         await_judged \"$n2\"\n\
         printf 'x' > {g1:?}\n\
         wait_f {s3:?}\n\
         printf 's4\\n' > mode.txt\n\
         n4=$(submit mode.txt)\n\
         await_judged \"$n4\"\n\
         printf 'x' > {g3:?}\n\
         exit 1",
        s1 = s1_ready,
        g1 = gate1,
        s3 = s3_ready,
        g3 = gate3,
    );
    let out = pr27_run_scripted(&ws, &[&a1, &a2]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r1 = read_json(&ws.run.join("results/1/1.json"));
    assert_eq!(r1["verdict"], "judge_fault", "{r1}");
    assert_eq!(r1["fault"], "invalid_withdrawal", "{r1}");
    let rec_meta = read_json(&ws.run.join("record/record.json"));
    assert_eq!(rec_meta["measure"], json!(15.0));
}

#[test]
fn bwrap_custom_referee_confinement_and_blind_rejection_immutability() {
    let ws = pr27_ws();
    let auth_path = ws.config_dir().join("accounts/openai/auth.json");
    let cfg_path = ws.run.join("config.json");
    let ref_py = format!(
        r#"import json, os, pathlib, sys
_ = json.load(sys.stdin)
leaked = []
if os.environ.get("GH_TOKEN") or os.environ.get("SMENOS_RUN") or os.environ.get("SMENOS_BATON"):
    leaked.append("env")
if pathlib.Path("/baton").exists():
    leaked.append("/baton")
for p in [{auth:?}, {cfg:?}]:
    if pathlib.Path(p).exists():
        leaked.append(p)
msg = "LEAK:" + ",".join(leaked) if leaked else "CONFINED_OK"
print(json.dumps({{"actions": [{{"kind": "warn_agent", "agent": 1, "message": msg}}]}}))
"#,
        auth = auth_path,
        cfg = cfg_path,
    );
    write_bytes(&ws.package.join("referee/ref.py"), ref_py.as_bytes());
    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "roles": { "hunter": "blind", "auditor": "observe" },
            "objective": { "kind": "catalog" },
            "judge": {
                "command": "cat sub.json",
                "sandbox": "bwrap",
                "time_limit_seconds": 15,
                "memory_bytes": 134_217_728
            },
            "referee": {
                "command": "python3 \"$PACKAGE/referee/ref.py\"",
                "scope": "slot",
                "check_every_turns": 1,
                "time_limit_seconds": 15,
                "memory_bytes": 134_217_728
            }
        }),
    );
    ws.write_config(&json!({
        "package": ws.package,
        "agents": [
            { "role": "hunter", "model": "gpt-5" },
            { "role": "auditor", "model": "gpt-5" }
        ],
        "minutes": 5.0,
        "budget_dollars": 10.0,
        "sandbox": "none",
        "api_base": "http://127.0.0.1:9",
        "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
    }));
    let out = pr27_run_scripted(
        &ws,
        &[
            "printf '{\"status\":\"invalid\",\"code\":\"secret_blind\",\"feedback\":\"BLIND_CANARY_99\"}\\n' > sub.json\n\
             n1=$(submit sub.json)\n\
             await_judged \"$n1\"\n\
             printf '{\"event\":\"tool\",\"command\":\"check\",\"at\":1000}\\n' >> \"$session/journal.jsonl\"\n\
             run_wait inbox_suffix -referee-warn.md || exit 2\n\
             cat \"$SMENOS_SESSION\"/inbox/*-referee-warn.md > ref_msg.txt || exit 2\n\
             exit 1",
            "printf '{\"status\":\"invalid\",\"code\":\"obs_bad\",\"feedback\":\"OBS_VISIBLE_11\"}\\n' > sub.json\n\
             n2=$(submit sub.json)\n\
             await_judged \"$n2\"\n\
             exit 1",
        ],
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ref_msg = read(&ws.work(1, "ref_msg.txt"));
    assert!(
        ref_msg.contains("CONFINED_OK") && !ref_msg.contains("LEAK:"),
        "custom referee confinement failed: {ref_msg}"
    );
    let ref_checks = ws.events_named("referee_check");
    assert!(
        ref_checks.iter().any(|ev| ev["status"] == "ok"),
        "expected ok referee_check event: {ref_checks:?}"
    );
    let mut cfg = read_json(&ws.run.join("config.json"));
    cfg["agents"] = json!([
        { "role": "hunter", "baton": "observe", "model": "gpt-5" },
        { "role": "auditor", "baton": "observe", "model": "gpt-5" }
    ]);
    ws.write_config(&cfg);
    let dr = pr27_cmd(&ws)
        .arg("drain")
        .arg(&ws.run)
        .output()
        .expect("smenos drain");
    assert!(dr.status.success());
    let rej = read(&ws.run.join("catalog/rejected.json"));
    assert!(rej.contains("OBS_VISIBLE_11"), "{rej}");
    assert!(!rej.contains("BLIND_CANARY_99"), "{rej}");
}
