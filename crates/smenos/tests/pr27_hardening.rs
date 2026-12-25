use serde_json::{Value, json};
use std::fmt::Display;
use std::fs::Permissions;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn must<T, E: Display>(result: Result<T, E>, ctx: &str) -> T {
    match result {
        Ok(val) => val,
        Err(err) => panic!("{ctx}: {err}"),
    }
}

fn read_text(path: &Path) -> String {
    must(
        std::fs::read_to_string(path),
        &format!("read {}", path.display()),
    )
}

fn read_json(path: &Path) -> Value {
    must(
        serde_json::from_str(&read_text(path)),
        &format!("json {}", path.display()),
    )
}

fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        must(std::fs::create_dir_all(parent), "mkdir");
    }
    must(std::fs::write(path, bytes), "write");
}

fn write_json(path: &Path, value: &Value) {
    write_bytes(path, value.to_string().as_bytes());
}

struct Ws {
    root: PathBuf,
    package: PathBuf,
    run: PathBuf,
    config_dir: PathBuf,
}

impl Drop for Ws {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Ws {
    fn new(label: &str) -> Self {
        let base = must(
            Path::new(env!("CARGO_TARGET_TMPDIR")).canonicalize(),
            "canonicalize target tmpdir",
        );
        let root = base.join(format!(
            "pr27-hardening-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let package = root.join("package");
        let run = root.join("run");
        let config_dir = root.join("smenos-config");
        for dir in [&package, &run, &config_dir] {
            must(std::fs::create_dir_all(dir), "mkdir ws");
        }
        let acct = config_dir.join("accounts/openai");
        must(std::fs::create_dir_all(&acct), "mkdir acct");
        must(
            std::fs::set_permissions(&acct, Permissions::from_mode(0o700)),
            "chmod 700",
        );
        let auth = acct.join("auth.json");
        write_bytes(
            &auth,
            br#"{"provider":"openai-responses","api_key":"sk-pr27-fake-secret-canary"}"#,
        );
        must(
            std::fs::set_permissions(&auth, Permissions::from_mode(0o600)),
            "chmod 600",
        );
        write_bytes(&package.join("brief.md"), b"Solve.\n");
        Self {
            root,
            package,
            run,
            config_dir,
        }
    }

    fn cmd(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_smenos"));
        command
            .env("HOME", &self.root)
            .env("SMENOS_CONFIG_DIR", &self.config_dir)
            .env("SMENOS_TEST_CONTINUE_WAIT_SECONDS", "0")
            .env("GH_TOKEN", "ghp_CANARY_HOST_ENV_SECRET")
            .env("OPENAI_API_KEY", "sk_CANARY_HOST_ENV_OPENAI")
            .stdin(Stdio::null());
        command
    }

    fn run_scripted(&self, bodies: &[&str]) -> Output {
        let script_path = self.root.join("agent-driver.sh");
        let mut script = String::from(
            r#"#!/bin/sh
set -eu
session=$2
cd "$session/work"
trap 'rc=$?; if [ "$rc" -eq 1 ] && [ -d "$session" ]; then printf '\''{"event":"tool","command":"done","exit":0}\n{"event":"end","reason":"failed","fatal":true}\n'\'' >> "$session/journal.jsonl"; fi; exit "$rc"' EXIT
await_judged() {
python3 - "$1" <<'PY'
import ctypes, subprocess, sys
target = sys.argv[1] + "\t"
libc = ctypes.CDLL(None)
class TimeSpec(ctypes.Structure):
    _fields_ = [("tv_sec", ctypes.c_long), ("tv_nsec", ctypes.c_long)]
ts = TimeSpec(0, 15_000_000)
for _ in range(2000):
    out = subprocess.check_output(["results"], text=True)
    if any(line.startswith(target) for line in out.splitlines()):
        sys.exit(0)
    libc.nanosleep(ctypes.byref(ts), None)
sys.exit(1)
PY
}
case "$SMENOS_AGENT" in
"#,
        );
        for (idx, body) in bodies.iter().enumerate() {
            script.push_str(&format!("{})\n{}\n;;\n", idx + 1, body));
        }
        script.push_str("*) exit 2 ;;\nesac\n");
        write_bytes(&script_path, script.as_bytes());
        must(
            std::fs::set_permissions(&script_path, Permissions::from_mode(0o755)),
            "chmod +x driver",
        );
        must(
            self.cmd()
                .arg("run")
                .arg(&self.run)
                .env("SMENOS_TEST_AGENT_PROGRAM", &script_path)
                .output(),
            "smenos run",
        )
    }

    fn events(&self) -> Vec<Value> {
        read_text(&self.run.join("journal.jsonl"))
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| must(serde_json::from_str(line), "parse journal line"))
            .collect()
    }
}

#[test]
fn check_validation_and_test_judge_baseline_dedup() {
    let ws = Ws::new("check");
    write_bytes(&ws.package.join("baseline/rejected.json"), b"[]\n");
    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": { "command": "true", "sandbox": "none", "time_limit_seconds": 10, "memory_bytes": 67108864 }
        }),
    );
    let bad_base = must(
        ws.cmd().arg("check").arg(&ws.package).output(),
        "check baseline rejected.json",
    );
    assert!(!bad_base.status.success());
    assert!(String::from_utf8_lossy(&bad_base.stderr).contains("rejected.json"));
    let _ = std::fs::remove_dir_all(ws.package.join("baseline"));

    must(
        std::fs::create_dir_all(ws.package.join("judge")),
        "mkdir judge",
    );
    let outside = ws.root.join("outside.txt");
    write_bytes(&outside, b"secret\n");
    must(
        symlink(&outside, ws.package.join("judge/escape.txt")),
        "symlink escape",
    );
    let bad_link = must(
        ws.cmd().arg("check").arg(&ws.package).output(),
        "check judge symlink",
    );
    assert!(!bad_link.status.success());
    let _ = std::fs::remove_dir_all(ws.package.join("judge"));

    write_bytes(
        &ws.package.join("manifest.json"),
        br#"{"objective":{"kind":"pareto-frontier","metrics":{"a":"higher","a":"lower"}},"judge":{"command":"true","sandbox":"none","time_limit_seconds":10,"memory_bytes":67108864}}"#,
    );
    let dup_metric = must(
        ws.cmd().arg("check").arg(&ws.package).output(),
        "check dup metric",
    );
    assert!(!dup_metric.status.success());
    assert!(String::from_utf8_lossy(&dup_metric.stderr).contains("duplicate metric key"));

    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": { "command": "true", "sandbox": "none", "time_limit_seconds": 10, "memory_bytes": 67108864 }
        }),
    );
    write_json(
        &ws.run.join("config.json"),
        &json!({
            "package": ws.package,
            "agents": 3,
            "model": "gpt-5",
            "minutes": 5.0,
            "leg_dollars": 0.1,
            "budget_dollars": 0.3,
            "stall_dollars": 0.3,
            "sandbox": "none",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );
    let money_ok = must(ws.cmd().arg("check").arg(&ws.run).output(), "check 3x0.1");
    assert!(
        money_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&money_ok.stderr)
    );

    write_json(
        &ws.run.join("config.json"),
        &json!({
            "package": ws.package,
            "agents": 1,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 1.0,
            "agent_cpus": 0.005,
            "sandbox": "none",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );
    let bad_cpu = must(
        ws.cmd().arg("check").arg(&ws.run).output(),
        "check 0.005 cpu",
    );
    assert!(!bad_cpu.status.success());

    let cat_ws = Ws::new("test-judge-base");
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
                "memory_bytes": 67108864
            }
        }),
    );
    let tj = must(
        cat_ws
            .cmd()
            .arg("test-judge")
            .arg(&cat_ws.package)
            .arg(&cand)
            .arg("--json")
            .output(),
        "test-judge dup baseline",
    );
    assert!(
        !tj.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&tj.stderr)
    );
    let tj_json: Value = must(
        serde_json::from_slice(&tj.stdout),
        &format!(
            "parse tj json stderr={}",
            String::from_utf8_lossy(&tj.stderr)
        ),
    );
    assert_eq!(tj_json["status"], "invalid");
    assert_eq!(tj_json["code"], "duplicate_key");
}

#[test]
fn host_shell_subshell_env_scrub_exit3_and_unread_stdin_timeout() {
    let ws = Ws::new("host-shell");
    let big_role = "r".repeat(262_144);
    let fifo = ws.root.join("hang.fifo");
    let mkfifo_st = must(
        Command::new("mkfifo").arg(&fifo).status(),
        "mkfifo hang.fifo",
    );
    assert!(mkfifo_st.success());
    let judge_cmd = format!(
        "sub=$(cat ans.txt); \
         if [ \"$sub\" = \"env\" ]; then \
           if [ -n \"${{SMENOS_PROXY_SOCKET:-}}\" ]; then exit 9; fi; \
           chk=$(printf 'subshell_ok'); \
           printf '{{\"status\":\"valid\",\"score\":1.0,\"feedback\":\"%s\"}}\\n' \"$chk\"; \
         elif [ \"$sub\" = \"hang\" ]; then \
           exec 3<>\"{}\"; read _ <&3; \
         elif [ \"$sub\" = \"quota\" ]; then \
           printf 'rate limited\\n' >&2; exit 3; \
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
                "memory_bytes": 134217728
            }
        }),
    );
    write_json(
        &ws.run.join("config.json"),
        &json!({
            "package": ws.package,
            "agents": [{ "role": big_role, "model": "gpt-5" }],
            "minutes": 5.0,
            "budget_dollars": 5.0,
            "sandbox": "none",
            "api_base": "http://127.0.0.1:9",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );
    let out = ws.run_scripted(&["printf 'env\\n' > ans.txt\n\
         n1=$(submit ans.txt)\n\
         await_judged \"$n1\"\n\
         printf 'hang\\n' > ans.txt\n\
         n2=$(submit ans.txt)\n\
         await_judged \"$n2\"\n\
         printf 'quota\\n' > ans.txt\n\
         submit ans.txt > /dev/null\n\
         exit 1"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events_dbg = ws.events();
    assert_eq!(
        read_json(&ws.run.join("results/1/1.json"))["verdict"],
        "valid",
        "events={events_dbg:?}"
    );
    assert!(
        ws.run.join("results/1/2.json").exists(),
        "events={events_dbg:?}"
    );
    let r2 = read_json(&ws.run.join("results/1/2.json"));
    assert_eq!(r2["verdict"], "judge_fault");
    assert_eq!(r2["fault"], "judge_timeout");
    let end_ev = ws
        .events()
        .into_iter()
        .rfind(|ev| ev["event"] == "end")
        .unwrap();
    assert_eq!(end_ev["reason"], "judge_usage_limit");
    assert_eq!(end_ev["output_last_line"], "rate limited");
    assert!(!ws.run.join("results/1/3.json").exists());
}

#[test]
fn concurrent_forward_withdrawal_and_out_of_order_min_delta_non_regression() {
    let ws = Ws::new("concurrent");
    let gate1 = ws.root.join("gate1.fifo");
    let gate3 = ws.root.join("gate3.fifo");
    let s1_ready = ws.root.join("s1.ready");
    let s3_ready = ws.root.join("s3.ready");
    assert!(must(Command::new("mkfifo").arg(&gate1).status(), "mkfifo 1").success());
    assert!(must(Command::new("mkfifo").arg(&gate3).status(), "mkfifo 3").success());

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
                "memory_bytes": 134217728
            }
        }),
    );
    write_json(
        &ws.run.join("config.json"),
        &json!({
            "package": ws.package,
            "agents": 2,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 10.0,
            "sandbox": "none",
            "api_base": "http://127.0.0.1:9",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );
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
    let out = ws.run_scripted(&[&a1, &a2]);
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
    let ws = Ws::new("bwrap-ref");
    let auth_path = ws.config_dir.join("accounts/openai/auth.json");
    let cfg_path = ws.run.join("config.json");
    let ref_py = format!(
        "import json, os, pathlib, sys\n\
         _ = json.load(sys.stdin)\n\
         leaked = []\n\
         if os.environ.get('GH_TOKEN') or os.environ.get('SMENOS_RUN'):\n\
             leaked.append('env')\n\
         for p in [{auth:?}, {cfg:?}]:\n\
             if pathlib.Path(p).exists():\n\
                 leaked.append(p)\n\
         msg = 'LEAK:' + ','.join(leaked) if leaked else 'CONFINED_OK'\n\
         print(json.dumps({{'actions':[{{'kind':'warn_agent','agent':1,'message':msg}}]}}))\n",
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
                "memory_bytes": 134217728
            },
            "referee": {
                "command": "python3 \"$PACKAGE/referee/ref.py\"",
                "time_limit_seconds": 15,
                "memory_bytes": 134217728
            }
        }),
    );
    write_json(
        &ws.run.join("config.json"),
        &json!({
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
        }),
    );
    let out = ws.run_scripted(&[
        "printf '{\"status\":\"invalid\",\"code\":\"secret_blind\",\"feedback\":\"BLIND_CANARY_99\"}\\n' > sub.json\n\
         n1=$(submit sub.json)\n\
         await_judged \"$n1\"\n\
         python3 - <<'PY'\n\
import ctypes, os, sys\n\
libc = ctypes.CDLL(None)\n\
class TS(ctypes.Structure):\n\
    _fields_ = [('s', ctypes.c_long), ('n', ctypes.c_long)]\n\
ts = TS(0, 15_000_000)\n\
inbox = os.path.join(os.environ['SMENOS_SESSION'], 'inbox')\n\
for _ in range(2000):\n\
    if os.path.isdir(inbox):\n\
        for f in os.listdir(inbox):\n\
            txt = open(os.path.join(inbox, f)).read()\n\
            if 'CONFINED_OK' in txt:\n\
                open('ref_msg.txt', 'w').write(txt)\n\
                sys.exit(0)\n\
            if 'LEAK:' in txt:\n\
                sys.exit(9)\n\
    libc.nanosleep(ctypes.byref(ts), None)\n\
sys.exit(8)\n\
PY\n\
         exit 1",
        "printf '{\"status\":\"invalid\",\"code\":\"obs_bad\",\"feedback\":\"OBS_VISIBLE_11\"}\\n' > sub.json\n\
         n2=$(submit sub.json)\n\
         await_judged \"$n2\"\n\
         exit 1",
    ]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut cfg = read_json(&ws.run.join("config.json"));
    cfg["agents"] = json!([
        { "role": "hunter", "baton": "observe", "model": "gpt-5" },
        { "role": "auditor", "baton": "observe", "model": "gpt-5" }
    ]);
    write_json(&ws.run.join("config.json"), &cfg);
    let dr = must(ws.cmd().arg("drain").arg(&ws.run).output(), "smenos drain");
    assert!(dr.status.success());
    let rej = read_text(&ws.run.join("catalog/rejected.json"));
    assert!(rej.contains("OBS_VISIBLE_11"), "{rej}");
    assert!(!rej.contains("BLIND_CANARY_99"), "{rej}");
}
