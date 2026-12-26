use serde_json::{Value, json};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn must<T, E: Display>(res: Result<T, E>, context: &str) -> T {
    match res {
        Ok(val) => val,
        Err(err) => panic!("{context}: {err}"),
    }
}

fn must_opt<T>(opt: Option<T>, context: &str) -> T {
    match opt {
        Some(val) => val,
        None => panic!("{context}: missing value"),
    }
}

fn mk_ws(tag: &str) -> (PathBuf, PathBuf) {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from("/var/tmp"));
    let root = base.join(format!(
        "fleet-eval-{tag}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let cfg = root.join("cfg");
    let acct = cfg.join("accounts").join("openai");
    must(std::fs::create_dir_all(&acct), "mkdir account");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        must(
            std::fs::set_permissions(&acct, std::fs::Permissions::from_mode(0o700)),
            "chmod account",
        );
    }
    let auth = acct.join("auth.json");
    must(
        std::fs::write(&auth, "{\"api_key\":\"placeholder\"}\n"),
        "write auth",
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        must(
            std::fs::set_permissions(&auth, std::fs::Permissions::from_mode(0o600)),
            "chmod auth",
        );
    }
    (root, cfg)
}

fn run_smenos(cfg: &Path, args: &[&str]) -> Output {
    must(
        Command::new(env!("CARGO_BIN_EXE_smenos"))
            .env("SMENOS_CONFIG_DIR", cfg)
            .args(args)
            .stdin(Stdio::null())
            .output(),
        "run smenos",
    )
}

#[test]
fn check_json_error_flag_order_and_preflight_warnings() {
    let (root, cfg) = mk_ws("check");
    let bad_pkg = root.join("bad-pkg");
    must(std::fs::create_dir_all(&bad_pkg), "mkdir bad-pkg");
    must(
        std::fs::write(bad_pkg.join("brief.md"), "Find issues.\n"),
        "write brief",
    );
    must(
        std::fs::write(
            bad_pkg.join("manifest.json"),
            json!({
                "roles": { "hunter": "seed" },
                "objective": { "kind": "catalog" },
                "judge": {
                    "command": "true",
                    "time_limit_seconds": 30,
                    "memory_bytes": 134_217_728
                }
            })
            .to_string(),
        ),
        "write manifest",
    );

    let bad_pkg_str = must_opt(bad_pkg.to_str(), "bad_pkg utf8");
    let err_out = run_smenos(&cfg, &["check", "--json", bad_pkg_str]);
    assert_eq!(err_out.status.code(), Some(1));
    let parsed_err: Value = must(serde_json::from_slice(&err_out.stdout), "parse error json");
    assert_eq!(parsed_err["status"], "error");
    assert!(must_opt(parsed_err["error"].as_str(), "error str").contains("catalog"));

    let warn_pkg = root.join("warn-pkg");
    let warn_pkg_str = must_opt(warn_pkg.to_str(), "warn_pkg utf8");
    let init_out = run_smenos(
        &cfg,
        &["init-package", warn_pkg_str, "--objective", "catalog"],
    );
    assert!(init_out.status.success());

    let raw_mani = must(std::fs::read(warn_pkg.join("manifest.json")), "read mani");
    let mut mani: Value = must(serde_json::from_slice(&raw_mani), "parse mani");
    mani["roles"] = json!({ "breaker": "blind", "prover": "observe" });
    must(
        std::fs::write(warn_pkg.join("manifest.json"), mani.to_string()),
        "write mani",
    );
    must(
        std::fs::write(warn_pkg.join("judge/secret.txt"), "PRIVATE_SEED_VALUE_99\n"),
        "write secret",
    );
    must(
        std::fs::write(
            warn_pkg.join("public/leaked.txt"),
            "PRIVATE_SEED_VALUE_99\n",
        ),
        "write leaked",
    );
    must(
        std::fs::remove_file(warn_pkg.join("judge/judge.py")),
        "rm judge.py",
    );

    let pkg_chk = run_smenos(&cfg, &["check", "--json", warn_pkg_str]);
    assert!(pkg_chk.status.success());
    let pkg_rep: Value = must(serde_json::from_slice(&pkg_chk.stdout), "parse pkg report");
    let pkg_warns = must_opt(pkg_rep["warnings"].as_array(), "warnings array")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(pkg_warns.contains("breaker"), "{pkg_warns}");
    assert!(pkg_warns.contains("judge.py"), "{pkg_warns}");
    assert!(pkg_warns.contains("leaked.txt"), "{pkg_warns}");

    let run_dir = root.join("warn-run");
    must(std::fs::create_dir_all(&run_dir), "mkdir warn-run");
    must(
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
        ),
        "write config",
    );
    let run_dir_str = must_opt(run_dir.to_str(), "run_dir utf8");
    let run_chk = run_smenos(&cfg, &["check", "--json", run_dir_str]);
    assert!(run_chk.status.success());
    let run_rep: Value = must(serde_json::from_slice(&run_chk.stdout), "parse run report");
    let run_warns = must_opt(run_rep["warnings"].as_array(), "run warnings array")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(run_warns.contains("prover"), "{run_warns}");
    assert!(run_warns.contains("stall_dollars"), "{run_warns}");
    assert!(run_warns.contains("time_limit_seconds"), "{run_warns}");
}

#[test]
fn test_judge_expect_baton_role_stdout_and_worker_spool_help() {
    let (root, cfg) = mk_ws("tj-spool");
    let pkg = root.join("pkg");
    let pkg_str = must_opt(pkg.to_str(), "pkg utf8");
    let init_out = run_smenos(&cfg, &["init-package", pkg_str, "--objective", "catalog"]);
    assert!(init_out.status.success());

    let sub_unlisted = root.join("sub-unlisted");
    must(std::fs::create_dir_all(&sub_unlisted), "mkdir sub-unlisted");
    must(
        std::fs::write(
            sub_unlisted.join("finding.json"),
            json!({ "key": "lemma:invented", "summary": "bad" }).to_string(),
        ),
        "write unlisted",
    );
    let sub_unlisted_str = must_opt(sub_unlisted.to_str(), "sub_unlisted utf8");
    let unlisted_out = run_smenos(
        &cfg,
        &[
            "test-judge",
            pkg_str,
            sub_unlisted_str,
            "--expect",
            "invalid",
            "--json",
        ],
    );
    assert!(
        unlisted_out.status.success(),
        "{}",
        String::from_utf8_lossy(&unlisted_out.stderr)
    );

    let baton_dir = root.join("baton");
    must(std::fs::create_dir_all(&baton_dir), "mkdir baton");
    must(
        std::fs::write(
            baton_dir.join("catalog.json"),
            json!([{ "id": 1, "key": "auth/bypass" }]).to_string(),
        ),
        "write catalog.json",
    );
    let sub_dup = root.join("sub-dup");
    must(std::fs::create_dir_all(&sub_dup), "mkdir sub-dup");
    must(
        std::fs::write(
            sub_dup.join("finding.json"),
            json!({ "key": "auth/bypass", "summary": "dup" }).to_string(),
        ),
        "write dup",
    );
    let baton_str = must_opt(baton_dir.to_str(), "baton utf8");
    let sub_dup_str = must_opt(sub_dup.to_str(), "sub_dup utf8");
    let dup_out = run_smenos(
        &cfg,
        &[
            "test-judge",
            pkg_str,
            sub_dup_str,
            "--baton",
            baton_str,
            "--role",
            "solver",
            "--expect",
            "invalid",
            "--json",
        ],
    );
    assert!(dup_out.status.success());

    must(
        std::fs::write(
            pkg.join("judge/judge.py"),
            "import sys\nprint('STDOUT_DIAG_901', flush=True)\nsys.exit(1)\n",
        ),
        "write crash judge",
    );
    let crash_out = run_smenos(
        &cfg,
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
    let crash_rep: Value = must(serde_json::from_slice(&crash_out.stdout), "parse crash");
    assert!(must_opt(crash_rep["feedback"].as_str(), "feedback").contains("STDOUT_DIAG_901"));

    let bin_dir = root.join("bin");
    must(std::fs::create_dir_all(&bin_dir), "mkdir bin");
    let submit_link = bin_dir.join("submit");
    let results_link = bin_dir.join("results");
    #[cfg(unix)]
    {
        must(
            std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_smenos"), &submit_link),
            "symlink submit",
        );
        must(
            std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_smenos"), &results_link),
            "symlink results",
        );
    }
    let sh = must(
        Command::new(&submit_link).arg("--help").output(),
        "submit --help",
    );
    assert!(sh.status.success());
    let rh = must(Command::new(&results_link).arg("-h").output(), "results -h");
    assert!(rh.status.success());
}

#[test]
fn python_tool_tier_eval_suite_passes_in_ci() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = must(
        manifest_dir.join("../..").canonicalize(),
        "canonicalize repo root",
    );
    let runner = repo_root.join("eval/run_eval.py");
    let runner_str = must_opt(runner.to_str(), "runner path utf8");
    let out = must(
        Command::new("python3")
            .args([
                "-B",
                runner_str,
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
            .output(),
        "run eval/run_eval.py --tier tool",
    );
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    let stderr_text = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tool-tier eval failed (status {:?}):\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        stdout_text,
        stderr_text
    );
    let summary: Value = must(
        serde_json::from_slice(&out.stdout),
        "parse run_eval.py json output",
    );
    assert_eq!(summary["passed_cases"], summary["total_cases"]);
    assert_eq!(summary["earned_checks"], summary["total_checks"]);
    assert_eq!(summary["total_cases"], json!(10));
    assert_eq!(summary["total_checks"], json!(27));
}
