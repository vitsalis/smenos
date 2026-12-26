#![allow(clippy::expect_used)]

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempWs {
    root: PathBuf,
    cfg: PathBuf,
}

impl TempWs {
    fn new(tag: &str) -> Self {
        let base = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .canonicalize()
            .expect("canonicalize CARGO_TARGET_TMPDIR");
        let root = base.join(format!(
            "fleet-eval-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let cfg = root.join("cfg");
        let acct = cfg.join("accounts").join("openai");
        std::fs::create_dir_all(&acct).expect("mkdir account");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&acct, std::fs::Permissions::from_mode(0o700))
                .expect("chmod account");
        }
        let auth = acct.join("auth.json");
        std::fs::write(&auth, "{\"api_key\":\"placeholder\"}\n").expect("write auth");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600))
                .expect("chmod auth");
        }
        Self { root, cfg }
    }
}

impl Drop for TempWs {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn run_smenos(cfg: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_smenos"))
        .env("SMENOS_CONFIG_DIR", cfg)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run smenos")
}

#[test]
fn check_preflight_warnings_with_leading_json_flag() {
    let ws = TempWs::new("check");
    let warn_pkg = ws.root.join("warn-pkg");
    let warn_pkg_str = warn_pkg.to_str().expect("warn_pkg utf8");
    let init_out = run_smenos(
        &ws.cfg,
        &["init-package", warn_pkg_str, "--objective", "catalog"],
    );
    assert!(init_out.status.success());

    let raw_mani = std::fs::read(warn_pkg.join("manifest.json")).expect("read mani");
    let mut mani: Value = serde_json::from_slice(&raw_mani).expect("parse mani");
    mani["roles"] = json!({ "breaker": "blind", "prover": "observe" });
    std::fs::write(warn_pkg.join("manifest.json"), mani.to_string()).expect("write mani");
    std::fs::write(warn_pkg.join("judge/secret.txt"), "PRIVATE_SEED_VALUE_99\n")
        .expect("write secret");
    std::fs::write(
        warn_pkg.join("public/leaked.txt"),
        "PRIVATE_SEED_VALUE_99\n",
    )
    .expect("write leaked");
    std::fs::remove_file(warn_pkg.join("judge/judge.py")).expect("rm judge.py");

    let pkg_chk = run_smenos(&ws.cfg, &["check", "--json", warn_pkg_str]);
    assert!(pkg_chk.status.success());
    let pkg_rep: Value = serde_json::from_slice(&pkg_chk.stdout).expect("parse pkg report");
    let pkg_warns = pkg_rep["warnings"]
        .as_array()
        .expect("warnings array")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(pkg_warns.contains("breaker"), "{pkg_warns}");
    assert!(pkg_warns.contains("judge.py"), "{pkg_warns}");
    assert!(pkg_warns.contains("leaked.txt"), "{pkg_warns}");

    let run_dir = ws.root.join("warn-run");
    std::fs::create_dir_all(&run_dir).expect("mkdir warn-run");
    std::fs::write(
        run_dir.join("config.json"),
        json!({
            "package": warn_pkg,
            "minutes": 30.0,
            "budget_dollars": 100.0,
            "stall_dollars": 0.5,
            "judge_model": "gpt-5",
            "judge_budget_dollars": 5.0,
            "prices": { "input": 1.0, "cached_input": 0.1, "output": 2.0 },
            "agents": [
                { "role": "breaker", "model": "gpt-5", "count": 2 }
            ]
        })
        .to_string(),
    )
    .expect("write config");
    let run_dir_str = run_dir.to_str().expect("run_dir utf8");
    let run_chk = run_smenos(&ws.cfg, &["check", "--json", run_dir_str]);
    assert!(run_chk.status.success());
    let run_rep: Value = serde_json::from_slice(&run_chk.stdout).expect("parse run report");
    let run_warns = run_rep["warnings"]
        .as_array()
        .expect("run warnings array")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(run_warns.contains("prover"), "{run_warns}");
    assert!(run_warns.contains("stall_dollars"), "{run_warns}");
    assert!(run_warns.contains("time_limit_seconds"), "{run_warns}");
}

#[test]
fn catalog_scaffold_baton_dedup_and_fault_stdout_diagnostic() {
    let ws = TempWs::new("tj-baton");
    let pkg = ws.root.join("pkg");
    let pkg_str = pkg.to_str().expect("pkg utf8");
    let init_out = run_smenos(
        &ws.cfg,
        &["init-package", pkg_str, "--objective", "catalog"],
    );
    assert!(init_out.status.success());

    let baton_dir = ws.root.join("baton");
    std::fs::create_dir_all(&baton_dir).expect("mkdir baton");
    std::fs::write(
        baton_dir.join("catalog.json"),
        json!([{ "id": 1, "key": "auth/bypass" }]).to_string(),
    )
    .expect("write catalog.json");
    let sub_dup = ws.root.join("sub-dup");
    std::fs::create_dir_all(&sub_dup).expect("mkdir sub-dup");
    std::fs::write(
        sub_dup.join("finding.json"),
        json!({ "key": "auth/bypass", "summary": "dup" }).to_string(),
    )
    .expect("write dup");
    let baton_str = baton_dir.to_str().expect("baton utf8");
    let sub_dup_str = sub_dup.to_str().expect("sub_dup utf8");
    let dup_out = run_smenos(
        &ws.cfg,
        &[
            "test-judge",
            pkg_str,
            sub_dup_str,
            "--baton",
            baton_str,
            "--expect",
            "invalid",
            "--json",
        ],
    );
    assert!(
        dup_out.status.success(),
        "{}",
        String::from_utf8_lossy(&dup_out.stderr)
    );
    let dup_rep: Value = serde_json::from_slice(&dup_out.stdout).expect("parse dup json");
    assert_eq!(dup_rep["judge"], "invalid");
    assert_eq!(dup_rep["code"], "duplicate_key");

    std::fs::write(
        pkg.join("judge/judge.py"),
        "import sys\nprint('STDOUT_DIAG_901', flush=True)\nsys.exit(1)\n",
    )
    .expect("write crash judge");
    let crash_out = run_smenos(
        &ws.cfg,
        &[
            "test-judge",
            pkg_str,
            sub_dup_str,
            "--expect",
            "invalid",
            "--json",
        ],
    );
    assert_eq!(crash_out.status.code(), Some(1));
    let crash_rep: Value = serde_json::from_slice(&crash_out.stdout).expect("parse crash");
    assert!(
        crash_rep["feedback"]
            .as_str()
            .expect("feedback")
            .contains("STDOUT_DIAG_901")
    );
}

#[test]
fn python_eval_harness_unit_regressions() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .join("../..")
        .canonicalize()
        .expect("canonicalize repo root");
    let eval_dir = repo_root.join("eval");
    let out = Command::new("python3")
        .arg("-B")
        .args(["-m", "unittest", "discover", "-s"])
        .arg(&eval_dir)
        .args(["-p", "test_*.py", "-v"])
        .stdin(Stdio::null())
        .output()
        .expect("run eval unit regressions");
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    let stderr_text = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "eval unit regressions failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        stdout_text,
        stderr_text
    );
}

#[test]
fn python_tool_tier_eval_suite_passes_in_ci() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .join("../..")
        .canonicalize()
        .expect("canonicalize repo root");
    let runner = repo_root.join("eval/run_eval.py");
    let out = Command::new("python3")
        .arg("-B")
        .arg(&runner)
        .args([
            "run",
            "--tier",
            "tool",
            "--jobs",
            "4",
            "--json",
            "--smenos-bin",
            env!("CARGO_BIN_EXE_smenos"),
        ])
        .stdin(Stdio::null())
        .output()
        .expect("run eval/run_eval.py --tier tool");
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    let stderr_text = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tool-tier eval failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        stdout_text,
        stderr_text
    );
    let summary: Value =
        serde_json::from_slice(&out.stdout).expect("parse run_eval.py json output");
    assert_eq!(summary["passed_cases"], summary["total_cases"]);
    assert_eq!(summary["earned_checks"], summary["total_checks"]);
    assert_eq!(summary["total_cases"], json!(10));
    assert_eq!(summary["total_checks"], json!(27));
}
