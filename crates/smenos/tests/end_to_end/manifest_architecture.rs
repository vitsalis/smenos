use serde_json::{Value, json};
use std::fmt::Display;
use std::fs::Permissions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn must<T, E: Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error}"),
    }
}

fn some<T>(option: Option<T>, context: &str) -> T {
    match option {
        Some(value) => value,
        None => panic!("{context}"),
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
        &format!("parse json {}", path.display()),
    )
}

fn write_bytes(path: &Path, bytes: &[u8]) {
    if let Some(parent) = path.parent() {
        must(
            std::fs::create_dir_all(parent),
            &format!("mkdir {}", parent.display()),
        );
    }
    must(
        std::fs::write(path, bytes),
        &format!("write {}", path.display()),
    );
}

fn write_json(path: &Path, value: &Value) {
    write_bytes(path, value.to_string().as_bytes());
}

struct Workspace {
    root: PathBuf,
    package: PathBuf,
    run: PathBuf,
    config_dir: PathBuf,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Workspace {
    fn new(label: &str) -> Self {
        let base = must(
            Path::new(env!("CARGO_TARGET_TMPDIR")).canonicalize(),
            "canonicalize CARGO_TARGET_TMPDIR",
        );
        let root = base.join(format!(
            "manifest-arch-{label}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let package = root.join("package");
        let run = root.join("run");
        let config_dir = root.join("smenos-config");
        for dir in [&package, &run, &config_dir] {
            must(std::fs::create_dir_all(dir), "create workspace dir");
        }
        let openai_dir = config_dir.join("accounts/openai");
        must(std::fs::create_dir_all(&openai_dir), "create openai dir");
        must(
            std::fs::set_permissions(&openai_dir, Permissions::from_mode(0o700)),
            "chmod 700 openai dir",
        );
        let auth_file = openai_dir.join("auth.json");
        write_bytes(
            &auth_file,
            br#"{"provider":"openai-responses","api_key":"sk-manifest-test-key"}"#,
        );
        must(
            std::fs::set_permissions(&auth_file, Permissions::from_mode(0o600)),
            "chmod 600 auth.json",
        );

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
            .stdin(Stdio::null());
        command
    }

    fn write_agent_script(&self, bodies: &[&str], fatal_on_exit1: bool) -> PathBuf {
        let trap_line = if fatal_on_exit1 {
            "trap 'rc=$?; if [ \"$rc\" -eq 1 ] && [ -d \"$session\" ]; then printf '\\''{\"event\":\"tool\",\"command\":\"done\",\"exit\":0}\\n{\"event\":\"end\",\"reason\":\"failed\",\"fatal\":true}\\n'\\'' >> \"$session/journal.jsonl\"; fi; exit \"$rc\"' EXIT\n"
        } else {
            ""
        };
        let wait_fn = r#"run_wait() {
python3 - "$1" "$2" <<'PY'
import ctypes, json, os, subprocess, sys
mode, arg = sys.argv[1], sys.argv[2]
def check():
    if mode == "judged":
        out = subprocess.check_output(["results"], text=True)
        return any(line.startswith(arg + "\t") for line in out.splitlines())
    if mode == "inbox_contains":
        inbox = os.path.join(os.environ["SMENOS_SESSION"], "inbox")
        if not os.path.isdir(inbox):
            return False
        for name in os.listdir(inbox):
            p = os.path.join(inbox, name)
            try:
                if os.path.isfile(p) and arg in open(p, "r", encoding="utf-8", errors="replace").read():
                    return True
            except OSError:
                pass
        return False
    if mode == "baton_measure":
        try:
            return float(json.load(open("/baton/record.json"))["measure"]) == float(arg)
        except Exception:
            return False
    return False
watch_dir = "/baton" if mode == "baton_measure" else os.path.join(os.environ["SMENOS_SESSION"], "inbox")
if not check():
    libc = ctypes.CDLL("libc.so.6")
    fd = libc.inotify_init()
    libc.inotify_add_watch(fd, watch_dir.encode(), 0x3FC)
    while not check():
        os.read(fd, 4096)
    os.close(fd)
PY
}
"#;
        let mut script = format!(
            "#!/bin/sh\n\
             session=$2\n\
             export SMENOS_SESSION=\"$session\"\n\
             cd \"$session/work\" || exit 9\n\
             {wait_fn}\
             await_judged() {{ run_wait judged \"$1\"; }}\n\
             await_inbox() {{ run_wait inbox_contains \"$1\"; }}\n\
             await_baton_measure() {{ run_wait baton_measure \"$1\"; }}\n\
             idle() {{ f=\"$session/work/.idle.$$\"; mkfifo \"$f\" && exec 9<>\"$f\" && read _ <&9; }}\n\
             {trap_line}\
             case \"$SMENOS_AGENT\" in\n",
        );
        for (idx, body) in bodies.iter().enumerate() {
            script.push_str(&format!("{})\n{body}\n;;\n", idx + 1));
        }
        script.push_str("esac\n");
        let path = self.root.join("agent.sh");
        write_bytes(&path, script.as_bytes());
        must(
            std::fs::set_permissions(&path, Permissions::from_mode(0o755)),
            "chmod agent.sh",
        );
        path
    }

    fn run_scripted(&self, bodies: &[&str], fatal_on_exit1: bool) -> Output {
        let script = self.write_agent_script(bodies, fatal_on_exit1);
        must(
            self.cmd()
                .env("SMENOS_TEST_AGENT_PROGRAM", &script)
                .arg("run")
                .arg(&self.run)
                .output(),
            "run scripted smenos",
        )
    }

    fn status_json(&self) -> Value {
        let out = must(
            self.cmd()
                .arg("status")
                .arg(&self.run)
                .arg("--json")
                .output(),
            "smenos status --json",
        );
        assert!(
            out.status.success(),
            "status --json failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        must(serde_json::from_slice(&out.stdout), "parse status --json")
    }

    fn results_json(&self) -> Vec<Value> {
        let out = must(
            self.cmd()
                .arg("results")
                .arg(&self.run)
                .arg("--json")
                .output(),
            "smenos results --json",
        );
        assert!(
            out.status.success(),
            "results --json failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let val: Value = must(serde_json::from_slice(&out.stdout), "parse results --json");
        some(val.as_array(), "results array").clone()
    }

    fn journal_events(&self) -> Vec<Value> {
        read_text(&self.run.join("journal.jsonl"))
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| must(serde_json::from_str(line), "parse journal event"))
            .collect()
    }
}

#[test]
fn check_cli_validates_packages_and_runs_and_enforces_cross_schema_rejections() {
    let ws = Workspace::new("check-cli");
    let pkg_init = ws.root.join("scaffolded-pkg");
    let run_init = ws.root.join("scaffolded-run");

    let init_pkg_out = must(
        ws.cmd()
            .arg("init-package")
            .arg(&pkg_init)
            .args(["--objective", "single-direction"])
            .output(),
        "smenos init-package",
    );
    assert!(
        init_pkg_out.status.success(),
        "{}",
        String::from_utf8_lossy(&init_pkg_out.stderr)
    );

    write_bytes(&pkg_init.join("roles/solver.md"), b"Focus on precision.\n");
    write_bytes(&pkg_init.join("public/constants.txt"), b"42.5\n");
    write_bytes(&pkg_init.join("workspace/helper.py"), b"X = 42.5\n");
    write_bytes(
        &pkg_init.join("baseline/solution.json"),
        br#"{"value": 0.0}"#,
    );
    let mut mani = read_json(&pkg_init.join("manifest.json"));
    mani["requires"] = json!({
        "cpus": 1.0,
        "memory_bytes": 134_217_728,
        "context_tokens": 100_000
    });
    write_json(&pkg_init.join("manifest.json"), &mani);

    let chk_pkg_human = must(
        ws.cmd().arg("check").arg(&pkg_init).output(),
        "check pkg human",
    );
    assert!(
        chk_pkg_human.status.success(),
        "{}",
        String::from_utf8_lossy(&chk_pkg_human.stderr)
    );
    let pkg_human_txt = String::from_utf8_lossy(&chk_pkg_human.stdout);
    assert!(pkg_human_txt.contains("(ok)"), "{pkg_human_txt}");
    assert!(pkg_human_txt.contains("roles/solver.md"), "{pkg_human_txt}");

    let chk_pkg_json_out = must(
        ws.cmd().arg("check").arg(&pkg_init).arg("--json").output(),
        "check pkg json",
    );
    assert!(chk_pkg_json_out.status.success());
    let pkg_report: Value = must(
        serde_json::from_slice(&chk_pkg_json_out.stdout),
        "parse pkg check json",
    );
    assert_eq!(pkg_report["kind"], "package");
    assert_eq!(pkg_report["status"], "ok");
    assert_eq!(pkg_report["public"], true);
    assert_eq!(pkg_report["workspace"], true);
    assert_eq!(pkg_report["baseline"], json!(["solution.json"]));
    assert_eq!(pkg_report["roles"][0]["role"], "solver");
    assert_eq!(pkg_report["roles"][0]["baton"], "seed");
    assert_eq!(pkg_report["roles"][0]["has_role_brief"], true);

    let init_run_out = must(
        ws.cmd()
            .arg("init")
            .arg(&run_init)
            .arg("--package")
            .arg(&pkg_init)
            .args([
                "--agents",
                "1",
                "--minutes",
                "5.0",
                "--budget-dollars",
                "10.0",
            ])
            .output(),
        "smenos init run",
    );
    assert!(
        init_run_out.status.success(),
        "{}",
        String::from_utf8_lossy(&init_run_out.stderr)
    );

    let chk_run_human = must(
        ws.cmd().arg("check").arg(&run_init).output(),
        "check run human",
    );
    assert!(
        chk_run_human.status.success(),
        "{}",
        String::from_utf8_lossy(&chk_run_human.stderr)
    );
    assert!(String::from_utf8_lossy(&chk_run_human.stdout).contains("(ok)"));

    let chk_run_json_out = must(
        ws.cmd().arg("check").arg(&run_init).arg("--json").output(),
        "check run json",
    );
    assert!(chk_run_json_out.status.success());
    let run_report: Value = must(
        serde_json::from_slice(&chk_run_json_out.stdout),
        "parse run check json",
    );
    assert_eq!(run_report["kind"], "run");
    assert_eq!(run_report["status"], "ok");
    assert_eq!(run_report["agents"], 1);
    assert_eq!(run_report["slots"][0]["role"], "solver");
    assert_eq!(run_report["slots"][0]["baton"], "seed");

    let bad_cat_pkg = ws.root.join("bad-cat-pkg");
    write_bytes(&bad_cat_pkg.join("brief.md"), b"Find bugs.\n");
    write_json(
        &bad_cat_pkg.join("manifest.json"),
        &json!({
            "roles": { "hunter": "seed" },
            "objective": { "kind": "catalog" },
            "judge": {
                "command": "true",
                "time_limit_seconds": 10,
                "memory_bytes": 67_108_864
            }
        }),
    );
    let bad_cat_pkg_out = must(
        ws.cmd().arg("check").arg(&bad_cat_pkg).output(),
        "check seed on catalog manifest",
    );
    assert!(!bad_cat_pkg_out.status.success());
    assert!(
        String::from_utf8_lossy(&bad_cat_pkg_out.stderr)
            .contains("uses baton mode \"seed\" on a catalog objective"),
        "{}",
        String::from_utf8_lossy(&bad_cat_pkg_out.stderr)
    );

    let ok_cat_pkg = ws.root.join("ok-cat-pkg");
    write_bytes(&ok_cat_pkg.join("brief.md"), b"Find bugs.\n");
    write_json(
        &ok_cat_pkg.join("manifest.json"),
        &json!({
            "roles": { "hunter": "observe" },
            "objective": { "kind": "catalog" },
            "judge": {
                "command": "true",
                "time_limit_seconds": 10,
                "memory_bytes": 67_108_864
            }
        }),
    );
    let reject_with = |label: &str, pkg: &Path, patch: Value, needle: &str| {
        let mut cfg = json!({
            "package": pkg,
            "agents": 1,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 10.0,
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        });
        for (k, v) in some(patch.as_object(), "patch object") {
            cfg[k] = v.clone();
        }
        let dir = ws.root.join(format!("rej-{label}"));
        write_json(&dir.join("config.json"), &cfg);
        let out = must(ws.cmd().arg("check").arg(&dir).output(), label);
        assert!(
            !out.status.success(),
            "expected {label} to fail check, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains(needle),
            "{label}: expected {needle:?} in stderr, got: {err}"
        );
    };

    reject_with(
        "seed-on-catalog-cfg",
        &ok_cat_pkg,
        json!({ "baton": "seed" }),
        "resolves to baton mode \"seed\" on a catalog objective",
    );
    reject_with(
        "undeclared-role",
        &pkg_init,
        json!({ "agents": [{ "role": "alchemist", "model": "gpt-5" }] }),
        "requests unknown role \"alchemist\"",
    );
    reject_with(
        "leg-exceeds-per-agent",
        &pkg_init,
        json!({ "budget_dollars": 2.0, "leg_dollars": 3.0 }),
        "below leg_dollars",
    );
    reject_with(
        "stall-below-agents-times-leg",
        &ok_cat_pkg,
        json!({ "agents": 2, "budget_dollars": 20.0, "leg_dollars": 4.0, "stall_dollars": 7.5 }),
        "below agents * leg_dollars",
    );
    reject_with(
        "judge-model-without-budget",
        &pkg_init,
        json!({ "judge_model": "gpt-5-mini" }),
        "judge_model is set without judge_budget_dollars",
    );
    reject_with(
        "judge-budget-without-model",
        &pkg_init,
        json!({ "judge_budget_dollars": 2.0 }),
        "judge_budget_dollars is set without judge_model",
    );
    reject_with(
        "requires-cpus",
        &pkg_init,
        json!({ "agent_cpus": 0.5 }),
        "below package requires.cpus",
    );
    reject_with(
        "requires-memory",
        &pkg_init,
        json!({ "agent_memory_bytes": 67_108_864 }),
        "below package requires.memory_bytes",
    );
    reject_with(
        "requires-context",
        &pkg_init,
        json!({ "context_window_tokens": 50_000 }),
        "below package requires.context_tokens",
    );
}

#[test]
fn bwrap_overlay_workspace_public_allowlist_baseline_zero_and_seed_leg_reset() {
    let ws = Workspace::new("overlay-seed");
    write_bytes(&ws.package.join("brief.md"), b"Maximize answer.\n");
    write_bytes(&ws.package.join("public/ref.txt"), b"PUBLIC_REF_7\n");
    write_bytes(&ws.package.join("workspace/helper.sh"), b"echo HELPER_OK\n");
    write_bytes(&ws.package.join("workspace/answer"), b"1\n");
    write_bytes(&ws.package.join("baseline/answer"), b"10\n");
    write_bytes(&ws.package.join("referee/hidden.txt"), b"NO_ACCESS\n");
    write_bytes(
        &ws.package.join("judge/eval.py"),
        br#"import json, os, pathlib, sys
inp = json.loads(sys.stdin.read())
sub_dir = pathlib.Path(os.environ["SMENOS_SUBMISSION"])
val = float((sub_dir / "answer").read_text().strip())
if inp["submission_id"] == 0:
    assert inp["agent"] is None and inp["role"] is None and inp["leg"] is None
else:
    assert inp["agent"] == 1 and inp["role"] == "solver"
print(json.dumps({
    "status": "valid",
    "score": val,
    "feedback": f"id={inp['submission_id']} leg={inp['leg']}"
}))
"#,
    );
    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "roles": { "solver": "seed" },
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "command": "python3 \"$PACKAGE/judge/eval.py\"",
                "sandbox": "bwrap",
                "concurrency": 1,
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728
            }
        }),
    );
    write_json(
        &ws.run.join("config.json"),
        &json!({
            "package": ws.package,
            "agents": 1,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 10.0,
            "leg_dollars": 1.0,
            "sandbox": "bwrap",
            "api_base": "http://127.0.0.1:9",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );

    let agent_body = r#"
rec_id=$(python3 -c 'import json; print(json.load(open("/baton/record.json"))["id"])')
if [ "$rec_id" = "0" ]; then
    test "$(cat /package/ref.txt)" = "PUBLIC_REF_7" || exit 31
    test ! -e /package/manifest.json || exit 32
    test ! -e /package/judge || exit 33
    test ! -e /package/referee || exit 34
    test ! -e /package/workspace || exit 35
    test ! -e /package/baseline || exit 36
    test "$(cat helper.sh)" = "echo HELPER_OK" || exit 37
    test "$(cat answer)" = "10" || exit 38
    echo CORRUPTED > helper.sh
    echo JUNK > scratch_junk.txt
    echo 25 > answer
    n=$(submit answer)
    await_judged "$n"
    printf '{"event":"model","input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
    exit 0
fi
test ! -e scratch_junk.txt || exit 41
test "$(cat helper.sh)" = "echo HELPER_OK" || exit 42
test "$(cat answer)" = "25" || exit 43
grep -q "seeded with the current record files (measure: 25)" "$session/task.md" || exit 44
echo verified > leg2_verified.txt
echo 30 > answer
n=$(submit answer)
await_judged "$n"
exit 1
"#;

    let out = ws.run_scripted(&[agent_body], true);
    assert!(
        out.status.success(),
        "overlay run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        read_text(&ws.package.join("workspace/helper.sh")),
        "echo HELPER_OK\n",
        "package/workspace/helper.sh must remain unmodified on host"
    );
    assert!(
        ws.run.join("agents/1/work/leg2_verified.txt").is_file(),
        "leg 2 verification marker missing"
    );

    let base_res = read_json(&ws.run.join("results/package/0.json"));
    assert_eq!(base_res["number"], 0);
    assert_eq!(base_res["agent"], Value::Null);
    assert_eq!(base_res["leg"], Value::Null);
    assert_eq!(base_res["verdict"], "valid");
    assert_eq!(base_res["measure"], 10.0);

    let rec_meta = read_json(&ws.run.join("record/record.json"));
    assert_eq!(rec_meta, json!({ "id": 2, "measure": 30.0 }));

    let events = ws.journal_events();
    assert!(
        events.iter().any(|ev| {
            ev["event"] == "leg_reset"
                && ev["agent"] == 1
                && ev["from_leg"] == 1
                && ev["leg"] == 2
                && ev["reason"] == "leg_budget"
        }),
        "expected leg_budget leg_reset event in journal: {events:?}"
    );
}

#[test]
fn ranked_catalog_min_delta_supersession_and_withdrawal_fallback() {
    let ws = Workspace::new("ranked-catalog");
    write_bytes(&ws.package.join("brief.md"), b"Catalog ranked findings.\n");
    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "objective": {
                "kind": "catalog",
                "rank": { "direction": "higher", "min_delta": 1.0 }
            },
            "judge": {
                "command": "cat finding.json",
                "sandbox": "none",
                "time_limit_seconds": 30,
                "memory_bytes": 67_108_864
            }
        }),
    );
    write_json(
        &ws.run.join("config.json"),
        &json!({
            "package": ws.package,
            "agents": 1,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 10.0,
            "sandbox": "none",
            "api_base": "http://127.0.0.1:9",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );

    let body = r#"
sub() {
    printf '%s\n' "$1" > finding.json
    n=$(submit finding.json)
    await_judged "$n"
}
sub '{"status":"valid","key":"k1","score":10.0,"feedback":"initial"}'
sub '{"status":"valid","key":"k1","score":10.8,"feedback":"within_delta"}'
cp "$SMENOS_BATON/catalog.json" snap_after_2.json
sub '{"status":"valid","key":"k1","score":12.5,"feedback":"supersedes_k1"}'
cp "$SMENOS_BATON/catalog.json" snap_after_3.json
sub '{"status":"valid","key":"k2","score":5.0,"withdraws":[3],"feedback":"withdraw_3_add_k2"}'
exit 1
"#;

    let out = ws.run_scripted(&[body], true);
    assert!(
        out.status.success(),
        "ranked catalog run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let work = ws.run.join("agents/1/work");
    let snap2 = read_json(&work.join("snap_after_2.json"));
    assert_eq!(
        snap2,
        json!([{ "id": 1, "key": "k1", "score": 10.0 }]),
        "10.8 within min_delta 1.0 should not displace incumbent #1 (10.0): {snap2}"
    );

    let snap3 = read_json(&work.join("snap_after_3.json"));
    assert_eq!(
        snap3,
        json!([{ "id": 3, "key": "k1", "score": 12.5 }]),
        "12.5 should automatically supersede #1 on key k1: {snap3}"
    );

    let final_cat = read_json(&ws.run.join("catalog/catalog.json"));
    assert_eq!(
        final_cat,
        json!([
            { "id": 2, "key": "k1", "score": 10.8 },
            { "id": 4, "key": "k2", "score": 5.0 }
        ]),
        "withdrawing #3 must fall back to second-best alive #2 (10.8) on k1: {final_cat}"
    );
    assert!(ws.run.join("catalog/2/finding.json").is_file());
    assert!(ws.run.join("catalog/4/finding.json").is_file());
    assert!(!ws.run.join("catalog/1").exists());
    assert!(!ws.run.join("catalog/3").exists());
}

#[test]
fn blind_role_vs_observe_role_isolation_and_rejected_json_filtering() {
    let ws = Workspace::new("blind-vs-observe");
    write_bytes(&ws.package.join("brief.md"), b"Maximize score.\n");
    write_bytes(
        &ws.package.join("roles/blind_solver.md"),
        b"Work independently.\n",
    );
    write_bytes(
        &ws.package.join("roles/observer.md"),
        b"Inspect baton state.\n",
    );
    write_bytes(
        &ws.package.join("baseline/verdict.json"),
        br#"{"status":"valid","score":500.0,"feedback":"baseline_500"}"#,
    );
    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "roles": {
                "blind_solver": "blind",
                "observer": "observe"
            },
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "command": "cat \"$SMENOS_SUBMISSION/verdict.json\"",
                "sandbox": "bwrap",
                "concurrency": 1,
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728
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
            "sandbox": "bwrap",
            "api_base": "http://127.0.0.1:9",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );

    let blind_agent = r#"
test -z "${SMENOS_BATON:-}" || exit 51
test ! -e /baton || exit 52
test ! -e verdict.json || exit 53
! grep -q "/baton" "$session/task.md" || exit 54
grep -q "Work independently." "$session/task.md" || exit 55

sub() {
    printf '%s\n' "$1" > verdict.json
    n=$(submit verdict.json)
    await_judged "$n"
}
sub '{"status":"invalid","code":"blind_code","feedback":"SECRET_BLIND_REJECT_99"}'
sub '{"status":"valid","score":100.0,"feedback":"blind_100"}'
results > blind_results_after_2.txt
sub '{"status":"valid","score":600.0,"feedback":"blind_600"}'
cat "$session/inbox"/*.md > blind_inbox_all.txt
exit 1
"#;

    let observe_agent = r#"
test "${SMENOS_BATON:-}" = "/baton" || exit 61
test -f /baton/record.json || exit 62
grep -q "Inspect baton state." "$session/task.md" || exit 63

sub() {
    printf '%s\n' "$1" > verdict.json
    n=$(submit verdict.json)
    await_judged "$n"
}
sub '{"status":"invalid","code":"obs_code","feedback":"PUBLIC_OBS_REJECT_11"}'
sub '{"status":"valid","score":50.0,"feedback":"obs_50"}'
results > obs_results_after_2.txt
await_baton_measure 600.0
cp /baton/rejected.json obs_seen_rejected.json
exit 1
"#;

    let out = ws.run_scripted(&[blind_agent, observe_agent], true);
    assert!(
        out.status.success(),
        "blind vs observe run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let blind_work = ws.run.join("agents/1/work");
    let obs_work = ws.run.join("agents/2/work");

    let blind_res_table = read_text(&blind_work.join("blind_results_after_2.txt"));
    assert!(
        blind_res_table.contains("2\tvalid\t100\trecord\t\"blind_100\""),
        "blind results table must evaluate standing solely against own leg (no leak of baseline 500): {blind_res_table}"
    );
    let blind_inbox = read_text(&blind_work.join("blind_inbox_all.txt"));
    assert!(
        blind_inbox.contains("Submission 2 is valid: measure 100.")
            && blind_inbox.contains("Submission 3 is valid: measure 600.")
            && !blind_inbox.contains("valid (record)"),
        "blind inbox feedback must omit global (record) standing tag: {blind_inbox}"
    );

    let obs_res_table = read_text(&obs_work.join("obs_results_after_2.txt"));
    assert!(
        obs_res_table.contains("2\tvalid\t50\t-\t\"obs_50\""),
        "observe results table must reflect global peer standing (50 < 500 is '-'): {obs_res_table}"
    );

    let seen_rejected_raw = read_text(&obs_work.join("obs_seen_rejected.json"));
    assert!(
        seen_rejected_raw.contains("PUBLIC_OBS_REJECT_11"),
        "observe rejected.json must contain non-blind rejections: {seen_rejected_raw}"
    );
    assert!(
        !seen_rejected_raw.contains("SECRET_BLIND_REJECT_99")
            && !seen_rejected_raw.contains("blind_code"),
        "observe rejected.json leaked blind agent's rejection: {seen_rejected_raw}"
    );
}

#[test]
fn judge_faults_invalid_codes_and_bounded_retries() {
    let ws = Workspace::new("faults-retries");
    write_bytes(&ws.package.join("brief.md"), b"Test judge outcomes.\n");
    must(
        std::fs::create_dir_all(ws.package.join("judge_state")),
        "mkdir judge_state",
    );
    write_bytes(
        &ws.package.join("judge/run.sh"),
        br#"mode=$(cat "$SMENOS_SUBMISSION/mode.txt")
if [ "$mode" = "retry_then_valid" ]; then
    cnt_file="$PACKAGE/judge_state/att_retry_then_valid"
    att=0
    if [ -f "$cnt_file" ]; then
        att=$(cat "$cnt_file")
    fi
    att=$((att + 1))
    printf '%s' "$att" > "$cnt_file"
    if [ "$att" -lt 3 ]; then
        printf '{"status":"retry","feedback":"transient lock %s"}\n' "$att"
    else
        printf '{"status":"valid","score":42.0,"feedback":"succeeded on try 3"}\n'
    fi
elif [ "$mode" = "retry_exhausted" ]; then
    printf '{"status":"retry","feedback":"device offline"}\n'
fi
"#,
    );
    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "command": "/bin/sh \"$PACKAGE/judge/run.sh\"",
                "sandbox": "none",
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728
            }
        }),
    );
    write_json(
        &ws.run.join("config.json"),
        &json!({
            "package": ws.package,
            "agents": 1,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 10.0,
            "sandbox": "none",
            "api_base": "http://127.0.0.1:9",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );

    let body = r#"
for m in retry_then_valid retry_exhausted; do
    printf '%s\n' "$m" > mode.txt
    n=$(submit mode.txt)
    await_judged "$n"
done
exit 1
"#;

    let out = ws.run_scripted(&[body], true);
    assert!(
        out.status.success(),
        "faults/retries run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let res = ws.results_json();
    assert_eq!(res.len(), 2, "{res:?}");

    assert_eq!(res[0]["verdict"], "valid");
    assert_eq!(res[0]["measure"], 42.0);
    assert_eq!(res[0]["standing"], "record");

    assert_eq!(res[1]["verdict"], "judge_fault");
    assert_eq!(res[1]["fault"], "judge_error");
    assert!(
        some(res[1]["feedback"].as_str(), "fb1")
            .contains("judge requested retry 3 times: device offline")
    );
}

fn read_http_headers(stream: &TcpStream) -> String {
    let mut reader = BufReader::new(must(stream.try_clone(), "clone stream"));
    let mut content_len: usize = 0;
    let mut headers = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        headers.push_str(&line);
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    if content_len > 0 {
        let mut body = vec![0_u8; content_len];
        let _ = reader.read_exact(&mut body);
    }
    headers
}

#[test]
fn host_metered_judge_model_and_judge_budget_dollars_stops_run_with_judge_budget() {
    let ws = Workspace::new("judge-budget");
    let listener = must(TcpListener::bind("127.0.0.1:0"), "bind judge mock server");
    let addr = must(listener.local_addr(), "judge mock addr");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop);
    let seen_headers = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_headers);

    let server = std::thread::spawn(move || {
        for incoming in listener.incoming() {
            if stop_clone.load(Ordering::SeqCst) {
                break;
            }
            let Ok(mut stream) = incoming else {
                break;
            };
            let head = read_http_headers(&stream);
            if head.is_empty() {
                continue;
            }
            must(seen_clone.lock(), "lock seen headers").push(head);
            let payload = json!({
                "id": "resp_judge_1",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "score=15" }]
                }],
                "usage": {
                    "input_tokens": 50_000,
                    "input_tokens_details": { "cached_tokens": 0 },
                    "output_tokens": 10_000
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(Shutdown::Both);
        }
    });

    write_bytes(&ws.package.join("brief.md"), b"LLM-judged task.\n");
    write_bytes(
        &ws.package.join("judge/llm_judge.py"),
        br#"import json, os, socket, sys
_inp = json.loads(sys.stdin.read())
sock_path = os.environ["SMENOS_PROXY_SOCKET"]
body = json.dumps({"model": "gpt-5-judge", "input": "grade this"}).encode("utf-8")
req = (
    b"POST /responses HTTP/1.1\r\n"
    b"Host: localhost\r\n"
    b"Content-Type: application/json\r\n"
    b"Content-Length: " + str(len(body)).encode("ascii") + b"\r\n"
    b"Connection: close\r\n\r\n" + body
)
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.connect(sock_path)
s.sendall(req)
raw = b""
while True:
    chunk = s.recv(4096)
    if not chunk:
        break
    raw += chunk
s.close()
assert b"200 OK" in raw.split(b"\r\n", 1)[0]
print(json.dumps({"status": "valid", "score": 15.0, "feedback": "graded via proxy"}))
"#,
    );
    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "command": "python3 \"$PACKAGE/judge/llm_judge.py\"",
                "sandbox": "bwrap",
                "concurrency": 1,
                "time_limit_seconds": 30,
                "memory_bytes": 134_217_728
            }
        }),
    );
    write_json(
        &ws.run.join("config.json"),
        &json!({
            "package": ws.package,
            "agents": 1,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 10.0,
            "judge_model": {
                "provider": "openai-responses",
                "model": "gpt-5-judge",
                "api_base": format!("http://{addr}"),
                "prices": { "input": 10.0, "cached_input": 1.0, "output": 20.0 }
            },
            "judge_budget_dollars": 1.0,
            "sandbox": "bwrap",
            "api_base": "http://127.0.0.1:9",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );

    let agent_body = r#"
echo candidate1 > answer
n1=$(submit answer)
await_judged "$n1"
echo candidate2 > answer
submit answer >/dev/null
idle
"#;

    let out = ws.run_scripted(&[agent_body], false);
    stop.store(true, Ordering::SeqCst);
    let _ = TcpStream::connect(addr);
    assert!(server.join().is_ok());

    assert!(
        out.status.success(),
        "judge_budget run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "smenos: the run ended: judge_budget\n"
    );

    let headers = must(seen_headers.lock(), "lock seen headers");
    assert_eq!(headers.len(), 2);
    assert!(
        headers[0]
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-manifest-test-key"),
        "proxy must inject bearer auth for judge_model: {:?}",
        headers[0]
    );

    let status = ws.status_json();
    assert_eq!(status["ended_reason"], "judge_budget");
    let judge_spend = some(
        status["judge_spend_dollars"].as_f64(),
        "judge_spend_dollars",
    );
    assert!(
        (judge_spend - 1.4).abs() < 1e-9,
        "expected $1.40 judge spend, got {judge_spend}"
    );
    let results = ws.results_json();
    assert_eq!(results[0]["verdict"], "valid");
    let res_spend = some(results[0]["spend_dollars"].as_f64(), "result spend_dollars");
    assert!((res_spend - 0.7).abs() < 1e-9);
}

#[test]
fn relay_referee_wrap_up_warning_exit_zero_continuation_quiesced_stall_and_stall_dollars() {
    let ws_quiesce = Workspace::new("relay-quiesce");
    write_bytes(&ws_quiesce.package.join("brief.md"), b"Relay default.\n");
    write_json(
        &ws_quiesce.package.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "command": "echo '{\"status\":\"valid\",\"score\":10.0}'",
                "sandbox": "none",
                "time_limit_seconds": 30,
                "memory_bytes": 67_108_864
            }
        }),
    );
    write_json(
        &ws_quiesce.run.join("config.json"),
        &json!({
            "package": ws_quiesce.package,
            "agents": 1,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 10.0,
            "leg_dollars": 1.0,
            "context_window_tokens": 2_000_000,
            "sandbox": "none",
            "api_base": "http://127.0.0.1:9",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );

    let quiesce_body = r#"
if [ ! -e turn1_marker.txt ]; then
    printf 'keep-across-exit-0\n' > turn1_marker.txt
    printf '{"event":"tool","command":"work_step","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"model","input_tokens":860000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
    exit 0
fi
test "$(cat turn1_marker.txt)" = "keep-across-exit-0" || exit 71
grep -q "85% of its leg budget" "$session/inbox"/*wrap-up-budget.md || exit 72
printf 'verified\n' > turn2_saw_wrap_up.txt
exit 0
"#;

    let out_q = ws_quiesce.run_scripted(&[quiesce_body], false);
    assert!(
        out_q.status.success(),
        "relay quiesce run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out_q.stdout),
        String::from_utf8_lossy(&out_q.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_q.stdout),
        "smenos: the run ended: stalled\n"
    );
    assert!(
        ws_quiesce
            .run
            .join("agents/1/work/turn2_saw_wrap_up.txt")
            .is_file()
    );
    let q_status = ws_quiesce.status_json();
    assert_eq!(q_status["ended_reason"], "stalled");
    assert_eq!(q_status["agents"][0]["leg"], 1);
    let q_starts = ws_quiesce
        .journal_events()
        .iter()
        .filter(|ev| ev["event"] == "agent_start" && ev["agent"] == 1)
        .count();
    assert_eq!(q_starts, 2);

    let ws_stall = Workspace::new("relay-stall-dollars");
    write_bytes(&ws_stall.package.join("brief.md"), b"Stall budget test.\n");
    write_json(
        &ws_stall.package.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "command": "cat score.json",
                "sandbox": "none",
                "time_limit_seconds": 30,
                "memory_bytes": 67_108_864
            }
        }),
    );
    write_json(
        &ws_stall.run.join("config.json"),
        &json!({
            "package": ws_stall.package,
            "agents": 1,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 10.0,
            "leg_dollars": 1.0,
            "stall_dollars": 1.5,
            "context_window_tokens": 5_000_000,
            "sandbox": "none",
            "api_base": "http://127.0.0.1:9",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );

    let stall_body = r#"
if [ ! -e "$SMENOS_RUN/results/1/1.json" ]; then
    printf '{"status":"valid","score":10.0,"feedback":"init"}\n' > score.json
    n=$(submit score.json)
    await_judged "$n"
    printf '{"event":"tool","command":"t1","exit":0}\n' >> "$session/journal.jsonl"
    printf '{"event":"model","input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
    exit 0
fi
printf '{"event":"tool","command":"t2","exit":0}\n' >> "$session/journal.jsonl"
printf '{"event":"model","input_tokens":600000,"cached_input_tokens":0,"output_tokens":0}\n' >> "$session/journal.jsonl"
idle
"#;

    let out_s = ws_stall.run_scripted(&[stall_body], false);
    assert!(
        out_s.status.success(),
        "stall_dollars run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out_s.stdout),
        String::from_utf8_lossy(&out_s.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_s.stdout),
        "smenos: the run ended: stalled\n"
    );
    let s_status = ws_stall.status_json();
    assert_eq!(s_status["ended_reason"], "stalled");
    assert_eq!(s_status["agents"][0]["leg"], 2);
}

#[test]
fn custom_command_referee_emits_warn_agent_reset_leg_and_stop_run() {
    let ws = Workspace::new("custom-referee");
    write_bytes(&ws.package.join("brief.md"), b"Custom referee protocol.\n");
    write_bytes(
        &ws.package.join("referee/ref.py"),
        br#"import json, os, pathlib, sys
inp = json.loads(sys.stdin.read())
run_dir = pathlib.Path(os.environ["SMENOS_RUN"])
total = inp["total_submissions"]
(run_dir / f"ref_seen_{total}.json").write_text(json.dumps(inp))
if total == 1:
    out = {"actions": [{"kind": "warn_agent", "agent": 1, "message": "CUSTOM_REF_WARN_TOKEN"}]}
elif total == 2:
    out = {"actions": [{"kind": "reset_leg", "agent": 1, "reason": "custom pivot requested"}]}
else:
    out = {"actions": [{"kind": "stop_run", "reason": "target reached by custom referee"}]}
print(json.dumps(out))
"#,
    );
    write_json(
        &ws.package.join("manifest.json"),
        &json!({
            "objective": { "kind": "single-direction", "direction": "higher" },
            "judge": {
                "command": "cat score.json",
                "sandbox": "none",
                "time_limit_seconds": 30,
                "memory_bytes": 67_108_864
            },
            "referee": {
                "command": "python3 \"$PACKAGE/referee/ref.py\"",
                "sandbox": "none",
                "time_limit_seconds": 15,
                "memory_bytes": 134_217_728
            }
        }),
    );
    write_json(
        &ws.run.join("config.json"),
        &json!({
            "package": ws.package,
            "agents": 1,
            "model": "gpt-5",
            "minutes": 5.0,
            "budget_dollars": 10.0,
            "sandbox": "none",
            "api_base": "http://127.0.0.1:9",
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 }
        }),
    );

    let agent_body = r#"
if [ ! -e "$SMENOS_RUN/results/1/2.json" ]; then
    printf '{"status":"valid","score":10.0,"feedback":"s1"}\n' > score.json
    n1=$(submit score.json)
    await_judged "$n1"
    await_inbox "CUSTOM_REF_WARN_TOKEN"
    printf 'warn_received\n' > "$SMENOS_RUN/warn_ack.txt"
    printf '{"status":"valid","score":20.0,"feedback":"s2"}\n' > score.json
    n2=$(submit score.json)
    await_judged "$n2"
    idle
fi
printf 'leg2_active\n' > "$SMENOS_RUN/leg2_ack.txt"
printf '{"status":"valid","score":30.0,"feedback":"s3"}\n' > score.json
n3=$(submit score.json)
await_judged "$n3"
idle
"#;

    let out = ws.run_scripted(&[agent_body], false);
    assert!(
        out.status.success(),
        "custom referee run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "smenos: the run ended: stalled\n"
    );
    assert_eq!(
        read_text(&ws.run.join("warn_ack.txt")).trim(),
        "warn_received"
    );
    assert_eq!(
        read_text(&ws.run.join("leg2_ack.txt")).trim(),
        "leg2_active"
    );

    let ref_inp1 = read_json(&ws.run.join("ref_seen_1.json"));
    assert_eq!(ref_inp1["agents"][0]["leg"], 1);
    assert_eq!(ref_inp1["active_baton_ids"], json!([1]));

    let ref_inp3 = read_json(&ws.run.join("ref_seen_3.json"));
    assert_eq!(ref_inp3["agents"][0]["leg"], 2);
    assert_eq!(ref_inp3["active_baton_ids"], json!([3]));

    let events = ws.journal_events();
    let ref_checks: Vec<&Value> = events
        .iter()
        .filter(|ev| ev["event"] == "referee_check" && ev["trigger"] == "command")
        .collect();
    assert_eq!(ref_checks.len(), 3, "{ref_checks:?}");
    assert!(ref_checks.iter().all(|ev| ev["status"] == "ok"));
    assert!(
        events.iter().any(|ev| {
            ev["event"] == "leg_reset"
                && ev["reason"] == "referee"
                && ev["diagnosis"] == "custom pivot requested"
                && ev["from_leg"] == 1
                && ev["leg"] == 2
        }),
        "expected custom referee leg_reset in journal: {events:?}"
    );
}

#[test]
fn manifest_and_config_reject_duplicate_keys_in_metric_spec_and_referee() {
    let ws = Workspace::new("dup-keys");
    write_bytes(&ws.package.join("brief.md"), b"Brief.\n");

    let cases: &[(&str, &str)] = &[
        (
            "metric-spec-dup-direction",
            r#"{"objective":{"kind":"pareto-frontier","metrics":{"score":{"direction":"higher","direction":"lower"}}},"judge":{"command":"echo ok","sandbox":"none","time_limit_seconds":30,"memory_bytes":67108864}}"#,
        ),
        (
            "metric-spec-dup-min-delta",
            r#"{"objective":{"kind":"catalog","rank":{"direction":"higher","min_delta":0.1,"min_delta":0.2}},"judge":{"command":"echo ok","sandbox":"none","time_limit_seconds":30,"memory_bytes":67108864}}"#,
        ),
        (
            "referee-dup-sandbox",
            r#"{"objective":{"kind":"single-direction","direction":"higher"},"judge":{"command":"echo ok","sandbox":"none","time_limit_seconds":30,"memory_bytes":67108864},"referee":{"command":"echo ok","sandbox":"bwrap","sandbox":"none"}}"#,
        ),
        (
            "referee-dup-check-every-turns",
            r#"{"objective":{"kind":"single-direction","direction":"higher"},"judge":{"command":"echo ok","sandbox":"none","time_limit_seconds":30,"memory_bytes":67108864},"referee":{"kind":"plateau","check_every_turns":5,"check_every_turns":10}}"#,
        ),
    ];

    for (label, raw_manifest) in cases {
        write_bytes(&ws.package.join("manifest.json"), raw_manifest.as_bytes());
        let out = must(
            Command::new(env!("CARGO_BIN_EXE_smenos"))
                .env("SMENOS_CONFIG_DIR", &ws.config_dir)
                .args(["check"])
                .arg(&ws.package)
                .output(),
            label,
        );
        assert_eq!(
            out.status.code(),
            Some(1),
            "{label} must fail check; stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("duplicate field"), "{label}: {err}");
    }

    write_bytes(
        &ws.package.join("manifest.json"),
        br#"{"objective":{"kind":"single-direction","direction":"higher"},"judge":{"command":"echo ok","sandbox":"none","time_limit_seconds":30,"memory_bytes":67108864}}"#,
    );
    let raw_cfg = format!(
        r#"{{"package":{},"agents":1,"model":"gpt-5","minutes":5.0,"budget_dollars":5.0,"sandbox":"none","api_base":"http://127.0.0.1:9","prices":{{"input":1.0,"cached_input":0.1,"output":2.0}},"referee":{{"command":"echo ok","sandbox":"bwrap","sandbox":"none"}}}}"#,
        json!(ws.package),
    );
    write_bytes(&ws.run.join("config.json"), raw_cfg.as_bytes());
    let cfg_out = must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", &ws.config_dir)
            .args(["check"])
            .arg(&ws.run)
            .output(),
        "config referee dup sandbox",
    );
    assert_eq!(cfg_out.status.code(), Some(1));
    let cfg_err = String::from_utf8_lossy(&cfg_out.stderr);
    assert!(cfg_err.contains("duplicate field"), "{cfg_err}");
}
