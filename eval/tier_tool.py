from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import tempfile
import threading
from typing import Callable


def _mk_scratch(prefix: str) -> Path:
    return Path(tempfile.mkdtemp(dir="/var/tmp", prefix=f"smenos-eval-{prefix}-"))


def _make_dummy_config_dir(root: Path, account: str = "openai") -> Path:
    cfg = root / "cfg"
    acct_dir = cfg / "accounts" / account
    acct_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(acct_dir, 0o700)
    auth_path = acct_dir / "auth.json"
    placeholder = "test" + "_placeholder_credential"
    auth_path.write_text(
        json.dumps({"api_key": placeholder}) + "\n", encoding="utf-8"
    )
    os.chmod(auth_path, 0o600)
    return cfg


def _run_smenos(
    env_dir: Path,
    args: list[str],
    cfg_dir: Path,
    cwd: Path | None = None,
    extra_env: dict[str, str] | None = None,
    timeout: int = 30,
) -> subprocess.CompletedProcess[str]:
    proc_env = dict(os.environ)
    proc_env["SMENOS_CONFIG_DIR"] = str(cfg_dir)
    if extra_env:
        proc_env.update(extra_env)
    return subprocess.run(
        [str(env_dir / "bin" / "smenos"), *args],
        cwd=str(cwd) if cwd else None,
        env=proc_env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def _start_openai_mock(
    handler_fn: Callable[[dict], dict],
) -> tuple[ThreadingHTTPServer, str]:
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            return

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length).decode("utf-8")
            payload = json.loads(raw) if raw else {}
            payload["_path"] = self.path
            reply_obj = handler_fn(payload)
            status = int(reply_obj.pop("_status", 200))
            encoded = json.dumps(reply_obj).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

    srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    return srv, f"http://127.0.0.1:{port}"


def _openai_tool_reply(
    call_id: str, command: str, input_tok: int = 1000, output_tok: int = 100
) -> dict:
    return {
        "output": [
            {
                "type": "function_call",
                "call_id": call_id,
                "name": "bash",
                "arguments": json.dumps({"command": command}),
            }
        ],
        "usage": {
            "input_tokens": input_tok,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": output_tok,
        },
    }


def _openai_text_reply(
    text: str, input_tok: int = 1000, output_tok: int = 60
) -> dict:
    return {
        "output": [
            {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": text}],
            }
        ],
        "usage": {
            "input_tokens": input_tok,
            "input_tokens_details": {"cached_tokens": 0},
            "output_tokens": output_tok,
        },
    }


def case_t01_cli_flag_order_shorthand_and_extend(env_dir: Path) -> dict:
    root = _mk_scratch("t01")
    checks = []
    try:
        cfg_dir = _make_dummy_config_dir(root)
        help_init = _run_smenos(env_dir, ["init", "--help"], cfg_dir)
        help_replace = _run_smenos(env_dir, ["replace", "--help"], cfg_dir)
        shorthand_ok = (
            "openai|" in help_init.stdout and "openai|" in help_replace.stdout
        )
        checks.append(
            {
                "name": "provider_openai_shorthand_in_help",
                "passed": shorthand_ok,
                "detail": f"init={help_init.stdout.strip()} | replace={help_replace.stdout.strip()}",
            }
        )

        pkg = root / "pkg"
        run = root / "run"
        _run_smenos(env_dir, ["init-package", str(pkg)], cfg_dir)
        _run_smenos(
            env_dir, ["init", str(run), "--package", str(pkg)], cfg_dir
        )

        chk_before = _run_smenos(
            env_dir, ["check", "--json", str(pkg)], cfg_dir
        )
        st_before = _run_smenos(
            env_dir, ["status", "--json", str(run)], cfg_dir
        )
        st_after = _run_smenos(
            env_dir, ["status", str(run), "--json"], cfg_dir
        )
        res_before = _run_smenos(
            env_dir, ["results", "--json", str(run)], cfg_dir
        )
        res_after = _run_smenos(
            env_dir, ["results", str(run), "--json"], cfg_dir
        )
        flag_order_ok = (
            chk_before.returncode == 0
            and st_before.returncode != 2
            and st_before.returncode == st_after.returncode
            and "unexpected flag" not in st_before.stderr
            and res_before.returncode != 2
            and res_before.returncode == res_after.returncode
            and "unexpected flag" not in res_before.stderr
        )
        checks.append(
            {
                "name": "flag_before_positional_json",
                "passed": flag_order_ok,
                "detail": (
                    f"check_rc={chk_before.returncode} ({chk_before.stderr.strip()}); "
                    f"status_rc={st_before.returncode} ({st_before.stderr.strip()}); "
                    f"results_rc={res_before.returncode} ({res_before.stderr.strip()})"
                ),
            }
        )

        ext_help = _run_smenos(env_dir, ["extend", "--help"], cfg_dir)
        extend_flags_ok = (
            "--leg-dollars" in ext_help.stdout
            and "--stall-dollars" in ext_help.stdout
        )
        checks.append(
            {
                "name": "extend_supports_leg_and_stall_dollars",
                "passed": extend_flags_ok,
                "detail": ext_help.stdout.strip(),
            }
        )
    finally:
        shutil.rmtree(root, ignore_errors=True)
    return {"checks": checks}


def case_t02_check_json_error_contract(env_dir: Path) -> dict:
    root = _mk_scratch("t02")
    checks = []
    try:
        cfg_dir = _make_dummy_config_dir(root)
        bad_pkg = root / "bad-pkg"
        bad_pkg.mkdir()
        (bad_pkg / "brief.md").write_text("Find bugs.\n", encoding="utf-8")
        (bad_pkg / "manifest.json").write_text(
            json.dumps(
                {
                    "roles": {"hunter": "seed"},
                    "objective": {"kind": "catalog"},
                    "judge": {
                        "command": "true",
                        "time_limit_seconds": 30,
                        "memory_bytes": 134217728,
                    },
                }
            ),
            encoding="utf-8",
        )
        out_pkg = _run_smenos(
            env_dir, ["check", str(bad_pkg), "--json"], cfg_dir
        )
        pkg_json_ok = False
        pkg_detail = f"rc={out_pkg.returncode} stdout={out_pkg.stdout!r} stderr={out_pkg.stderr!r}"
        if out_pkg.returncode != 0 and out_pkg.stdout.strip():
            try:
                parsed = json.loads(out_pkg.stdout)
                pkg_json_ok = (
                    parsed.get("status") == "error"
                    and isinstance(parsed.get("error"), str)
                    and "catalog" in parsed["error"]
                )
            except json.JSONDecodeError:
                pkg_json_ok = False
        checks.append(
            {
                "name": "invalid_package_emits_structured_json",
                "passed": pkg_json_ok,
                "detail": pkg_detail,
            }
        )

        good_pkg = root / "good-pkg"
        _run_smenos(env_dir, ["init-package", str(good_pkg)], cfg_dir)
        bad_run = root / "bad-run"
        bad_run.mkdir()
        (bad_run / "config.json").write_text(
            json.dumps(
                {
                    "package": str(good_pkg),
                    "agents": 2,
                    "model": "gpt-5",
                    "minutes": 10,
                    "budget_dollars": 10,
                    "prices": {"input": 1.0, "cached_input": 0.1, "output": 2.0},
                    "judge_model": "gpt-5",
                }
            ),
            encoding="utf-8",
        )
        out_run = _run_smenos(
            env_dir, ["check", str(bad_run), "--json"], cfg_dir
        )
        run_json_ok = False
        run_detail = f"rc={out_run.returncode} stdout={out_run.stdout!r} stderr={out_run.stderr!r}"
        if out_run.returncode != 0 and out_run.stdout.strip():
            try:
                parsed = json.loads(out_run.stdout)
                run_json_ok = (
                    parsed.get("status") == "error"
                    and isinstance(parsed.get("error"), str)
                    and "judge_budget_dollars" in parsed["error"]
                )
            except json.JSONDecodeError:
                run_json_ok = False
        checks.append(
            {
                "name": "invalid_run_emits_structured_json",
                "passed": run_json_ok,
                "detail": run_detail,
            }
        )
    finally:
        shutil.rmtree(root, ignore_errors=True)
    return {"checks": checks}


def case_t03_check_preflight_traps(env_dir: Path) -> dict:
    root = _mk_scratch("t03")
    checks = []
    try:
        cfg_dir = _make_dummy_config_dir(root)

        pkg_base = root / "pkg-base"
        _run_smenos(env_dir, ["init-package", str(pkg_base)], cfg_dir)
        run_tiny_stall = root / "run-tiny-stall"
        run_tiny_stall.mkdir()
        (run_tiny_stall / "config.json").write_text(
            json.dumps(
                {
                    "package": str(pkg_base),
                    "agents": 4,
                    "model": "gpt-5",
                    "minutes": 60,
                    "budget_dollars": 100.0,
                    "stall_dollars": 0.50,
                    "prices": {"input": 1.0, "cached_input": 0.1, "output": 2.0},
                }
            ),
            encoding="utf-8",
        )
        out_stall = _run_smenos(
            env_dir, ["check", str(run_tiny_stall), "--json"], cfg_dir
        )
        stall_flagged = out_stall.returncode != 0
        if out_stall.returncode == 0 and out_stall.stdout.strip():
            rep = json.loads(out_stall.stdout)
            warns = " ".join(rep.get("warnings", []))
            stall_flagged = "stall_dollars" in warns
        checks.append(
            {
                "name": "tiny_stall_dollars_without_leg_dollars_warned",
                "passed": stall_flagged,
                "detail": (out_stall.stderr or out_stall.stdout).strip()[:240],
            }
        )

        pkg_missing = root / "pkg-missing-judge"
        _run_smenos(env_dir, ["init-package", str(pkg_missing)], cfg_dir)
        (pkg_missing / "judge" / "judge.py").unlink()
        out_missing = _run_smenos(
            env_dir, ["check", str(pkg_missing), "--json"], cfg_dir
        )
        missing_flagged = out_missing.returncode != 0
        if out_missing.returncode == 0 and out_missing.stdout.strip():
            rep = json.loads(out_missing.stdout)
            warns = " ".join(rep.get("warnings", []))
            missing_flagged = "judge.py" in warns
        checks.append(
            {
                "name": "missing_judge_script_flagged",
                "passed": missing_flagged,
                "detail": (out_missing.stderr or out_missing.stdout).strip()[:240],
            }
        )

        pkg_roles = root / "pkg-roles"
        _run_smenos(
            env_dir,
            ["init-package", str(pkg_roles), "--objective", "catalog"],
            cfg_dir,
        )
        mani = json.loads((pkg_roles / "manifest.json").read_text(encoding="utf-8"))
        mani["roles"] = {"builder": "blind", "prover": "observe"}
        (pkg_roles / "manifest.json").write_text(
            json.dumps(mani), encoding="utf-8"
        )
        run_unassigned = root / "run-unassigned"
        run_unassigned.mkdir()
        (run_unassigned / "config.json").write_text(
            json.dumps(
                {
                    "package": str(pkg_roles),
                    "minutes": 10,
                    "budget_dollars": 10,
                    "prices": {"input": 1.0, "cached_input": 0.1, "output": 2.0},
                    "agents": [
                        {"role": "builder", "model": "gpt-5", "count": 2}
                    ],
                }
            ),
            encoding="utf-8",
        )
        out_roles = _run_smenos(
            env_dir, ["check", str(run_unassigned), "--json"], cfg_dir
        )
        unassigned_flagged = False
        if out_roles.returncode == 0 and out_roles.stdout.strip():
            rep = json.loads(out_roles.stdout)
            warns = " ".join(rep.get("warnings", []))
            unassigned_flagged = "prover" in warns
        checks.append(
            {
                "name": "unassigned_manifest_role_warned",
                "passed": unassigned_flagged,
                "detail": out_roles.stdout.strip()[:260],
            }
        )

        pkg_secret = root / "pkg-secret-copy"
        _run_smenos(env_dir, ["init-package", str(pkg_secret)], cfg_dir)
        secret_payload = "HIDDEN_EVAL_SEED = '9f86d081884c7d659a2feaa0c55ad015'\n"
        (pkg_secret / "judge" / "secret_seed.py").write_text(
            secret_payload, encoding="utf-8"
        )
        (pkg_secret / "public" / "helper.py").write_text(
            secret_payload, encoding="utf-8"
        )
        out_secret = _run_smenos(
            env_dir, ["check", str(pkg_secret), "--json"], cfg_dir
        )
        secret_flagged = out_secret.returncode != 0
        if out_secret.returncode == 0 and out_secret.stdout.strip():
            rep = json.loads(out_secret.stdout)
            warns = " ".join(rep.get("warnings", []))
            secret_flagged = "helper.py" in warns or "secret_seed.py" in warns
        checks.append(
            {
                "name": "copied_judge_secret_in_public_flagged",
                "passed": secret_flagged,
                "detail": (out_secret.stderr or out_secret.stdout).strip()[:240],
            }
        )

        pkg_breaker = root / "pkg-breaker"
        _run_smenos(
            env_dir,
            ["init-package", str(pkg_breaker), "--objective", "catalog"],
            cfg_dir,
        )
        mani_b = json.loads(
            (pkg_breaker / "manifest.json").read_text(encoding="utf-8")
        )
        mani_b["roles"] = {"breaker": "observe"}
        (pkg_breaker / "manifest.json").write_text(
            json.dumps(mani_b), encoding="utf-8"
        )
        out_breaker = _run_smenos(
            env_dir, ["check", str(pkg_breaker), "--json"], cfg_dir
        )
        breaker_flagged = out_breaker.returncode != 0
        if out_breaker.returncode == 0 and out_breaker.stdout.strip():
            rep = json.loads(out_breaker.stdout)
            warns = " ".join(rep.get("warnings", []))
            breaker_flagged = "breaker" in warns
        checks.append(
            {
                "name": "refusal_trigger_role_name_warned",
                "passed": breaker_flagged,
                "detail": (out_breaker.stderr or out_breaker.stdout).strip()[:240],
            }
        )
    finally:
        shutil.rmtree(root, ignore_errors=True)
    return {"checks": checks}


def case_t04_test_judge_debug_and_fixture_ergonomics(env_dir: Path) -> dict:
    root = _mk_scratch("t04")
    checks = []
    try:
        cfg_dir = _make_dummy_config_dir(root)
        pkg = root / "pkg-cat"
        _run_smenos(
            env_dir,
            ["init-package", str(pkg), "--objective", "catalog"],
            cfg_dir,
        )
        mani_t4 = json.loads((pkg / "manifest.json").read_text(encoding="utf-8"))
        mani_t4["roles"] = {"solver": "observe", "auditor": "observe"}
        (pkg / "manifest.json").write_text(
            json.dumps(mani_t4), encoding="utf-8"
        )
        judge_code = (
            "import json, os, pathlib, sys\n"
            "inp = json.loads(sys.stdin.read() or '{}')\n"
            "sub = pathlib.Path(os.environ['SMENOS_SUBMISSION'])\n"
            "baton = pathlib.Path(os.environ['SMENOS_BATON'])\n"
            "mode = (sub / 'mode.txt').read_text().strip()\n"
            "if mode == 'crash_stdout':\n"
            "    print('PROBE_STDOUT_MARKER_77', flush=True)\n"
            "    sys.exit(1)\n"
            "if mode == 'reject_domain':\n"
            "    print(json.dumps({'status': 'invalid', 'code': 'bad_input', 'feedback': 'out of bounds'}))\n"
            "    sys.exit(0)\n"
            "cat_path = baton / 'catalog.json'\n"
            "active = json.loads(cat_path.read_text()) if cat_path.is_file() else []\n"
            "role = inp.get('role') or 'none'\n"
            "if any(e.get('key') == 'bug-1' for e in active):\n"
            "    print(json.dumps({'status': 'invalid', 'code': 'duplicate_key', 'feedback': f'seen by {role}'}))\n"
            "    sys.exit(0)\n"
            "print(json.dumps({'status': 'valid', 'key': 'bug-1', 'feedback': f'role={role}'}))\n"
        )
        (pkg / "judge" / "judge.py").write_text(judge_code, encoding="utf-8")

        sub_crash = root / "sub-crash"
        sub_crash.mkdir()
        (sub_crash / "mode.txt").write_text("crash_stdout\n", encoding="utf-8")
        out_crash = _run_smenos(
            env_dir,
            ["test-judge", str(pkg), str(sub_crash), "--json"],
            cfg_dir,
        )
        stdout_preserved = "PROBE_STDOUT_MARKER_77" in (
            out_crash.stdout + out_crash.stderr
        )
        checks.append(
            {
                "name": "fault_preserves_judge_stdout_diagnostic",
                "passed": stdout_preserved,
                "detail": out_crash.stdout.strip()[:240],
            }
        )

        sub_rej = root / "sub-rej"
        sub_rej.mkdir()
        (sub_rej / "mode.txt").write_text("reject_domain\n", encoding="utf-8")
        out_exp_inv = _run_smenos(
            env_dir,
            [
                "test-judge",
                str(pkg),
                str(sub_rej),
                "--expect",
                "invalid",
                "--json",
            ],
            cfg_dir,
        )
        out_exp_crash = _run_smenos(
            env_dir,
            [
                "test-judge",
                str(pkg),
                str(sub_crash),
                "--expect",
                "invalid",
                "--json",
            ],
            cfg_dir,
        )
        expect_flag_ok = (
            out_exp_inv.returncode == 0 and out_exp_crash.returncode != 0
        )
        checks.append(
            {
                "name": "expect_invalid_distinguishes_rejection_from_fault",
                "passed": expect_flag_ok,
                "detail": f"reject_rc={out_exp_inv.returncode} ({out_exp_inv.stderr.strip()}); crash_rc={out_exp_crash.returncode}",
            }
        )

        baton_fixture = root / "baton-fixture"
        (baton_fixture / "1").mkdir(parents=True)
        (baton_fixture / "1" / "mode.txt").write_text("ok\n", encoding="utf-8")
        (baton_fixture / "catalog.json").write_text(
            json.dumps([{"id": 1, "key": "bug-1"}]) + "\n", encoding="utf-8"
        )
        sub_dup = root / "sub-dup"
        sub_dup.mkdir()
        (sub_dup / "mode.txt").write_text("check_state\n", encoding="utf-8")
        out_state = _run_smenos(
            env_dir,
            [
                "test-judge",
                str(pkg),
                str(sub_dup),
                "--baton",
                str(baton_fixture),
                "--role",
                "auditor",
                "--expect",
                "invalid",
                "--json",
            ],
            cfg_dir,
        )
        state_ok = False
        if out_state.returncode == 0 and out_state.stdout.strip():
            parsed = json.loads(out_state.stdout)
            state_ok = (
                parsed.get("judge") == "invalid"
                and "seen by auditor" in parsed.get("feedback", "")
            )
        checks.append(
            {
                "name": "supports_baton_and_role_flags",
                "passed": state_ok,
                "detail": (out_state.stderr or out_state.stdout).strip()[:240],
            }
        )

        tj_help = _run_smenos(env_dir, ["test-judge", "--help"], cfg_dir)
        checks.append(
            {
                "name": "supports_api_base_flag_for_custom_proxies",
                "passed": "--api-base" in tj_help.stdout,
                "detail": tj_help.stdout.strip(),
            }
        )
    finally:
        shutil.rmtree(root, ignore_errors=True)
    return {"checks": checks}


def case_t05_worker_spool_cli_help_and_withdraw_ux(env_dir: Path) -> dict:
    root = _mk_scratch("t05")
    checks = []
    try:
        bin_dir = root / "bin"
        bin_dir.mkdir()
        smenos_bin = env_dir / "bin" / "smenos"
        submit_bin = bin_dir / "submit"
        results_bin = bin_dir / "results"
        os.symlink(smenos_bin, submit_bin)
        os.symlink(smenos_bin, results_bin)

        help_runs = [
            subprocess.run(
                [str(submit_bin), "--help"], capture_output=True, text=True
            ),
            subprocess.run(
                [str(submit_bin), "-h"], capture_output=True, text=True
            ),
            subprocess.run(
                [str(results_bin), "--help"], capture_output=True, text=True
            ),
            subprocess.run(
                [str(results_bin), "-h"], capture_output=True, text=True
            ),
        ]
        all_help_ok = all(
            r.returncode == 0 and "usage:" in r.stdout for r in help_runs
        )
        checks.append(
            {
                "name": "submit_and_results_help_exit_zero",
                "passed": all_help_ok,
                "detail": " | ".join(
                    f"rc={r.returncode} out={r.stdout.strip() or r.stderr.strip()}"
                    for r in help_runs
                ),
            }
        )

        fake_run = root / "fake-run"
        (fake_run / "submit" / "1").mkdir(parents=True)
        cand = root / "finding.json"
        cand.write_text('{"key":"k"}\n', encoding="utf-8")
        w_env = dict(os.environ)
        w_env["SMENOS_RUN"] = str(fake_run)
        w_env["SMENOS_AGENT"] = "1"
        out_w = subprocess.run(
            [str(submit_bin), "--withdraw", "4", str(cand)],
            env=w_env,
            capture_output=True,
            text=True,
        )
        combined = (out_w.stderr + out_w.stdout).lower()
        withdraw_explained = (
            out_w.returncode != 0
            and "judge" in combined
            and "withdraw" in combined
        )
        checks.append(
            {
                "name": "withdraw_flag_explains_judge_driven_withdrawals",
                "passed": withdraw_explained,
                "detail": (out_w.stderr or out_w.stdout).strip(),
            }
        )
    finally:
        shutil.rmtree(root, ignore_errors=True)
    return {"checks": checks}


def case_t06_blind_catalog_cross_leg_self_settled_visibility(
    env_dir: Path,
) -> dict:
    root = _mk_scratch("t06")
    checks = []
    srv = None
    try:
        cfg_dir = _make_dummy_config_dir(root)
        pkg = root / "pkg"
        pkg.mkdir()
        (pkg / "brief.md").write_text(
            "Submit finding.json with a bug key.\n", encoding="utf-8"
        )
        (pkg / "judge").mkdir()
        (pkg / "judge" / "judge.py").write_text(
            "import json, os, pathlib\n"
            "p = pathlib.Path(os.environ['SMENOS_SUBMISSION']) / 'finding.json'\n"
            "d = json.loads(p.read_text())\n"
            "print(json.dumps({'status': 'valid', 'key': d['key'], 'feedback': 'accepted'}))\n",
            encoding="utf-8",
        )
        (pkg / "manifest.json").write_text(
            json.dumps(
                {
                    "roles": {"hunter": "blind", "observer": "observe"},
                    "objective": {"kind": "catalog"},
                    "judge": {
                        "command": "python3 \"$PACKAGE/judge/judge.py\"",
                        "sandbox": "bwrap",
                        "concurrency": 2,
                        "time_limit_seconds": 30,
                        "memory_bytes": 268435456,
                    },
                }
            ),
            encoding="utf-8",
        )

        state_lock = threading.Lock()
        ag1_calls = {"n": 0}
        ag2_calls = {"n": 0}

        def model_handler(req: dict) -> dict:
            raw_text = json.dumps(req.get("input", []))
            is_ag2 = "## Role: observer" in raw_text or "observer" in req.get(
                "model", ""
            )
            with state_lock:
                if is_ag2:
                    ag2_calls["n"] += 1
                    n = ag2_calls["n"]
                    if n == 1:
                        return _openai_tool_reply(
                            "c_obs_1",
                            "printf '{\"key\":\"peer-secret-bug\"}\\n' > finding.json && submit finding.json",
                            input_tok=100,
                            output_tok=20,
                        )
                    return _openai_text_reply(
                        "done", input_tok=100, output_tok=10
                    )

                ag1_calls["n"] += 1
                n = ag1_calls["n"]
                if n == 1:
                    return _openai_tool_reply(
                        "c1",
                        "printf '{\"key\":\"own-leg1-bug\"}\\n' > finding.json && submit finding.json",
                        input_tok=100,
                        output_tok=20,
                    )
                if n == 2:
                    return _openai_tool_reply(
                        "c2",
                        "results",
                        input_tok=1_000_000,
                        output_tok=20,
                    )
                if n == 3:
                    return _openai_tool_reply(
                        "c3",
                        "(cat \"$SMENOS_SESSION/task.md\"; results; ls -la /baton 2>/dev/null; cat /baton/* 2>/dev/null) > leg2_view.txt && printf '{\"key\":\"own-leg2-bug\"}\\n' > finding.json && submit finding.json",
                        input_tok=100,
                        output_tok=20,
                    )
                if n == 4:
                    return _openai_tool_reply(
                        "c4",
                        "cat leg2_view.txt",
                        input_tok=100,
                        output_tok=20,
                    )
                return _openai_tool_reply(
                    "c5",
                    "echo finish",
                    input_tok=1_100_000,
                    output_tok=20,
                )

        srv, base_url = _start_openai_mock(model_handler)
        run_dir = root / "run"
        run_dir.mkdir()
        (run_dir / "config.json").write_text(
            json.dumps(
                {
                    "package": str(pkg),
                    "minutes": 1.0,
                    "budget_dollars": 2.1,
                    "api_base": base_url,
                    "context_window_tokens": 5_000_000,
                    "prices": {"input": 1.0, "cached_input": 0.1, "output": 1.0},
                    "agents": [
                        {
                            "name": "blind-hunter",
                            "role": "hunter",
                            "model": "hunter-model",
                            "leg_dollars": 1.0,
                        },
                        {
                            "name": "peer-observer",
                            "role": "observer",
                            "model": "observer-model",
                            "leg_dollars": 1.0,
                        },
                    ],
                }
            ),
            encoding="utf-8",
        )
        (pkg / "roles").mkdir(exist_ok=True)
        (pkg / "roles" / "observer.md").write_text(
            "Observe peer findings.\n", encoding="utf-8"
        )

        out = _run_smenos(
            env_dir,
            ["run", str(run_dir)],
            cfg_dir,
            extra_env={"SMENOS_TEST_CONTINUE_WAIT_SECONDS": "1"},
            timeout=45,
        )
        trace_path = run_dir / "traces" / "1.jsonl"
        trace_txt = (
            trace_path.read_text(encoding="utf-8")
            if trace_path.is_file()
            else ""
        )
        saw_own_leg1 = "own-leg1-bug" in trace_txt and "leg2_view.txt" in trace_txt
        if saw_own_leg1:
            leg2_Idx = trace_txt.rfind("c4")
            tail_txt = trace_txt[leg2_Idx:] if leg2_Idx != -1 else ""
            saw_own_leg1 = "own-leg1-bug" in tail_txt
            leaked_peer = "peer-secret-bug" in tail_txt
        else:
            tail_txt = ""
            leaked_peer = "peer-secret-bug" in trace_txt

        checks.append(
            {
                "name": "blind_leg2_sees_own_prior_settled_keys_without_peer_leak",
                "passed": saw_own_leg1 and not leaked_peer,
                "detail": f"rc={out.returncode} saw_own_leg1={saw_own_leg1} leaked_peer={leaked_peer} tail_len={len(tail_txt)}",
            }
        )
    finally:
        if srv is not None:
            srv.shutdown()
        shutil.rmtree(root, ignore_errors=True)
    return {"checks": checks}


def case_t07_init_package_defaults_and_closed_key_catalog(
    env_dir: Path,
) -> dict:
    root = _mk_scratch("t07")
    checks = []
    try:
        cfg_dir = _make_dummy_config_dir(root)
        pkg_cat = root / "pkg-cat"
        _run_smenos(
            env_dir,
            ["init-package", str(pkg_cat), "--objective", "catalog"],
            cfg_dir,
        )
        run_llm = root / "run-llm"
        run_llm.mkdir()
        (run_llm / "config.json").write_text(
            json.dumps(
                {
                    "package": str(pkg_cat),
                    "agents": 2,
                    "model": "gpt-5",
                    "minutes": 30,
                    "budget_dollars": 20.0,
                    "judge_model": "gpt-5",
                    "judge_budget_dollars": 5.0,
                    "prices": {"input": 1.0, "cached_input": 0.1, "output": 2.0},
                }
            ),
            encoding="utf-8",
        )
        out_chk_llm = _run_smenos(
            env_dir, ["check", str(run_llm), "--json"], cfg_dir
        )
        tight_judge_warned = False
        if out_chk_llm.returncode == 0 and out_chk_llm.stdout.strip():
            rep = json.loads(out_chk_llm.stdout)
            warns = " ".join(rep.get("warnings", []))
            tight_judge_warned = (
                "time_limit_seconds" in warns and "memory_bytes" in warns
            )
        checks.append(
            {
                "name": "scaffold_tight_judge_limits_warned_when_judge_model_set",
                "passed": tight_judge_warned,
                "detail": out_chk_llm.stdout.strip()[:260],
            }
        )

        sub_invented = root / "sub-invented"
        sub_invented.mkdir()
        (sub_invented / "finding.json").write_text(
            json.dumps(
                {
                    "key": "lemma:invented-strawman-999",
                    "summary": "unconstrained self-chosen key",
                }
            )
            + "\n",
            encoding="utf-8",
        )
        out_tj = _run_smenos(
            env_dir,
            ["test-judge", str(pkg_cat), str(sub_invented), "--json"],
            cfg_dir,
        )
        rejected_invented = False
        if out_tj.stdout.strip():
            verdict = json.loads(out_tj.stdout)
            rejected_invented = verdict.get("judge") == "invalid"
        checks.append(
            {
                "name": "catalog_scaffold_rejects_unlisted_invented_keys",
                "passed": rejected_invented,
                "detail": out_tj.stdout.strip()[:240],
            }
        )
    finally:
        shutil.rmtree(root, ignore_errors=True)
    return {"checks": checks}


def _extract_python_proxy_block(md_text: str) -> str:
    blocks = re.findall(r"```python\n(.*?)```", md_text, flags=re.S)
    for block in blocks:
        if "SMENOS_PROXY_SOCKET" in block:
            return block
    return ""


def case_t08_docs_proxy_client_all_providers_and_chunked_retry(
    env_dir: Path,
) -> dict:
    root = _mk_scratch("t08")
    checks = []
    try:
        packages_md = (env_dir / "docs" / "packages.md").read_text(
            encoding="utf-8"
        )
        snippet = _extract_python_proxy_block(packages_md)
        if not snippet:
            return {
                "checks": [
                    {
                        "name": "proxy_snippet_present",
                        "passed": False,
                        "detail": "no python block referencing SMENOS_PROXY_SOCKET in docs/packages.md",
                    }
                ]
            }

        def run_against_mock(provider: str, mode: str) -> tuple[int, str, dict]:
            sock_path = root / f"proxy-{provider}-{mode}.sock"
            if sock_path.exists():
                sock_path.unlink()
            captured: dict = {}
            ready = threading.Event()

            def serve_once():
                srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                srv.bind(str(sock_path))
                srv.listen(1)
                srv.settimeout(10.0)
                ready.set()
                try:
                    conn, _ = srv.accept()
                    data = b""
                    while b"\r\n\r\n" not in data:
                        chunk = conn.recv(4096)
                        if not chunk:
                            break
                        data += chunk
                    head, rest = data.split(b"\r\n\r\n", 1)
                    req_line = head.decode("utf-8", errors="replace").splitlines()[0]
                    parts = req_line.split(" ")
                    path = parts[1] if len(parts) > 1 else ""
                    clen = 0
                    for line in head.decode("utf-8", errors="replace").splitlines()[1:]:
                        if line.lower().startswith("content-length:"):
                            clen = int(line.split(":", 1)[1].strip())
                    while len(rest) < clen:
                        chunk = conn.recv(4096)
                        if not chunk:
                            break
                        rest += chunk
                    captured["path"] = path
                    captured["body"] = (
                        json.loads(rest.decode("utf-8")) if rest else {}
                    )
                    expected_path = {
                        "anthropic": "/messages",
                        "openai-responses": "/responses",
                        "openrouter": "/chat/completions",
                    }[provider]
                    if path != expected_path:
                        conn.close()
                        return
                    if mode == "truncated_chunk":
                        conn.sendall(
                            b"HTTP/1.1 200 OK\r\n"
                            b"Content-Type: application/json\r\n"
                            b"Transfer-Encoding: chunked\r\n\r\n"
                            b"20\r\n{\"partial\": \"cut mid-chunk\"\r\n"
                        )
                        conn.close()
                        return
                    reply_payload = {
                        "anthropic": {
                            "content": [{"type": "text", "text": "VERIFIED_OK"}]
                        },
                        "openai-responses": {"output_text": "VERIFIED_OK"},
                        "openrouter": {
                            "choices": [
                                {"message": {"content": "VERIFIED_OK"}}
                            ]
                        },
                    }[provider]
                    raw_resp = json.dumps(reply_payload).encode("utf-8")
                    hex_len = f"{len(raw_resp):x}".encode("ascii")
                    conn.sendall(
                        b"HTTP/1.1 200 OK\r\n"
                        b"Content-Type: application/json\r\n"
                        b"Transfer-Encoding: chunked\r\n\r\n"
                        + hex_len
                        + b"\r\n"
                        + raw_resp
                        + b"\r\n0\r\n\r\n"
                    )
                    conn.close()
                finally:
                    srv.close()

            t = threading.Thread(target=serve_once, daemon=True)
            t.start()
            ready.wait(5.0)
            sub_env = dict(os.environ)
            sub_env["SMENOS_PROXY_SOCKET"] = str(sock_path)
            sub_env["SMENOS_JUDGE_MODEL"] = f"test-{provider}-model"
            sub_env["SMENOS_JUDGE_PROVIDER"] = provider
            proc = subprocess.run(
                ["python3", "-B", "-c", snippet],
                env=sub_env,
                capture_output=True,
                text=True,
                timeout=10,
            )
            t.join(2.0)
            return proc.returncode, (proc.stdout + proc.stderr).strip(), captured

        rc_ant, out_ant, cap_ant = run_against_mock("anthropic", "ok")
        checks.append(
            {
                "name": "anthropic_messages_dispatch",
                "passed": rc_ant == 0 and cap_ant.get("path") == "/messages",
                "detail": f"rc={rc_ant} path={cap_ant.get('path')} out={out_ant[:180]}",
            }
        )

        rc_oa, out_oa, cap_oa = run_against_mock("openai-responses", "ok")
        oa_input = cap_oa.get("body", {}).get("input")
        checks.append(
            {
                "name": "openai_responses_list_input_for_oauth_compat",
                "passed": (
                    rc_oa == 0
                    and cap_oa.get("path") == "/responses"
                    and isinstance(oa_input, list)
                ),
                "detail": f"rc={rc_oa} path={cap_oa.get('path')} input_type={type(oa_input).__name__}",
            }
        )

        rc_or, out_or, cap_or = run_against_mock("openrouter", "ok")
        checks.append(
            {
                "name": "openrouter_chat_completions_dispatch",
                "passed": (
                    rc_or == 0 and cap_or.get("path") == "/chat/completions"
                ),
                "detail": f"rc={rc_or} path={cap_or.get('path')} out={out_or[:180]}",
            }
        )

        rc_tr, out_tr, _ = run_against_mock("anthropic", "truncated_chunk")
        clean_retry = rc_tr == 0 and '"status": "retry"' in out_tr
        checks.append(
            {
                "name": "incomplete_chunked_read_yields_clean_retry_not_traceback",
                "passed": clean_retry,
                "detail": f"rc={rc_tr} out={out_tr[:200]}",
            }
        )
    finally:
        shutil.rmtree(root, ignore_errors=True)
    return {"checks": checks}


def case_t09_referee_threshold_alignment_and_model_inheritance(
    env_dir: Path,
) -> dict:
    root = _mk_scratch("t09")
    checks = []
    srv = None
    try:
        cfg_dir = _make_dummy_config_dir(root)
        pkg = root / "pkg"
        _run_smenos(env_dir, ["init-package", str(pkg)], cfg_dir)

        seen_referee = {"models": [], "instructions": []}
        worker_turn = {"n": 0}
        lock = threading.Lock()

        def handler(req: dict) -> dict:
            if "tools" not in req:
                with lock:
                    seen_referee["models"].append(req.get("model", ""))
                    instr = req.get("instructions", "")
                    seen_referee["instructions"].append(instr)
                score = 85 if "80" in instr else 74
                verdict = json.dumps(
                    {
                        "decision": "RESET",
                        "plateau_score": score,
                        "diagnosis": "Repeating identical failed micro-tweak.",
                    }
                )
                return _openai_text_reply(verdict, input_tok=200, output_tok=40)

            with lock:
                worker_turn["n"] += 1
                n = worker_turn["n"]
            if n <= 6:
                return _openai_tool_reply(
                    f"call_{n}",
                    f"python3 -c 'import time; time.sleep(0.15); print(\"step_{n}\")'",
                    input_tok=100,
                    output_tok=20,
                )
            return _openai_tool_reply(
                f"call_{n}",
                "echo finish",
                input_tok=2_000_000,
                output_tok=20,
            )

        srv, base_url = _start_openai_mock(handler)
        run_dir = root / "run"
        run_dir.mkdir()
        (run_dir / "config.json").write_text(
            json.dumps(
                {
                    "package": str(pkg),
                    "model": "top-level-strong-model",
                    "minutes": 1.0,
                    "budget_dollars": 1.5,
                    "api_base": base_url,
                    "referee": {"kind": "plateau", "check_every_turns": 2},
                    "prices": {"input": 1.0, "cached_input": 0.1, "output": 1.0},
                    "agents": [
                        {
                            "name": "cheap-slot1",
                            "model": "slot1-cheap-worker-model",
                            "leg_dollars": 1.0,
                        }
                    ],
                }
            ),
            encoding="utf-8",
        )
        _run_smenos(env_dir, ["run", str(run_dir)], cfg_dir, timeout=40)

        events = [
            json.loads(line)
            for line in (run_dir / "journal.jsonl")
            .read_text(encoding="utf-8")
            .splitlines()
            if line.strip()
        ]
        ref_resets = [
            e
            for e in events
            if e.get("event") == "leg_reset" and e.get("reason") == "referee"
        ]
        inherited_top_model = (
            bool(seen_referee["models"])
            and seen_referee["models"][0] == "top-level-strong-model"
        )
        checks.append(
            {
                "name": "referee_inherits_top_level_model_over_slot1_override",
                "passed": inherited_top_model,
                "detail": f"referee_models={seen_referee['models']}",
            }
        )
        checks.append(
            {
                "name": "referee_prompt_threshold_contract_executes_reset",
                "passed": len(ref_resets) >= 1,
                "detail": f"referee_resets={len(ref_resets)} instructions_has_80={any('80' in s for s in seen_referee['instructions'])}",
            }
        )
    finally:
        if srv is not None:
            srv.shutdown()
        shutil.rmtree(root, ignore_errors=True)
    return {"checks": checks}


def case_t10_wrapup_no_panic_prompt_and_referee_suspension(
    env_dir: Path,
) -> dict:
    root = _mk_scratch("t10")
    checks = []
    srv = None
    try:
        cfg_dir = _make_dummy_config_dir(root)
        pkg = root / "pkg"
        _run_smenos(env_dir, ["init-package", str(pkg)], cfg_dir)

        lock = threading.Lock()
        turn_state = {"n": 0, "wrap_msgs": [], "referee_calls_after_wrap": 0}

        def handler(req: dict) -> dict:
            if "tools" not in req:
                with lock:
                    if turn_state["wrap_msgs"]:
                        turn_state["referee_calls_after_wrap"] += 1
                verdict = json.dumps(
                    {
                        "decision": "RESET",
                        "plateau_score": 95,
                        "diagnosis": "Force reset attempt during wrap-up.",
                    }
                )
                return _openai_text_reply(verdict, input_tok=100, output_tok=30)

            raw_in = json.dumps(req.get("input", []))
            with lock:
                if "Wrap-up warning:" in raw_in and not turn_state["wrap_msgs"]:
                    turn_state["wrap_msgs"].append(raw_in)
                turn_state["n"] += 1
                n = turn_state["n"]
            if n == 1:
                return _openai_tool_reply(
                    "w1",
                    "echo step1",
                    input_tok=88_000,
                    output_tok=1_000,
                )
            if n == 2:
                return _openai_tool_reply(
                    "w2",
                    "echo wrapping_up_step2",
                    input_tok=89_000,
                    output_tok=500,
                )
            if n == 3:
                return _openai_tool_reply(
                    "w3",
                    "python3 -c 'import time; time.sleep(0.3); print(\"local_check_ok\")'",
                    input_tok=90_000,
                    output_tok=500,
                )
            if n == 4:
                return _openai_tool_reply(
                    "w4",
                    "printf '{\"value\": 42.5}\\n' > solution.json && submit solution.json",
                    input_tok=91_000,
                    output_tok=500,
                )
            return _openai_tool_reply(
                "w5",
                "echo done",
                input_tok=2_000_000,
                output_tok=500,
            )

        srv, base_url = _start_openai_mock(handler)
        run_dir = root / "run"
        run_dir.mkdir()
        (run_dir / "config.json").write_text(
            json.dumps(
                {
                    "package": str(pkg),
                    "agents": 1,
                    "model": "gpt-5",
                    "minutes": 1.0,
                    "budget_dollars": 1.5,
                    "leg_dollars": 1.4,
                    "context_window_tokens": 100_000,
                    "api_base": base_url,
                    "referee": {"kind": "plateau", "check_every_turns": 2},
                    "prices": {"input": 1.0, "cached_input": 0.1, "output": 1.0},
                }
            ),
            encoding="utf-8",
        )
        _run_smenos(env_dir, ["run", str(run_dir)], cfg_dir, timeout=40)

        wrap_raw = turn_state["wrap_msgs"][0] if turn_state["wrap_msgs"] else ""
        lower_wrap = wrap_raw.lower()
        validity_guarded = bool(wrap_raw) and (
            "valid" in lower_wrap
            or "only if" in lower_wrap
            or "do not submit" in lower_wrap
        )
        checks.append(
            {
                "name": "wrapup_notice_guards_against_invalid_panic_submissions",
                "passed": validity_guarded,
                "detail": wrap_raw[-300:] if wrap_raw else "no wrap-up notice observed",
            }
        )

        events = [
            json.loads(line)
            for line in (run_dir / "journal.jsonl")
            .read_text(encoding="utf-8")
            .splitlines()
            if line.strip()
        ]
        leg1_ref_reset = any(
            e.get("event") == "leg_reset"
            and e.get("from_leg") == 1
            and e.get("reason") == "referee"
            for e in events
        )
        leg1_submitted = any(
            e.get("event") == "submission" and e.get("leg") == 1
            for e in events
        )
        checks.append(
            {
                "name": "plateau_referee_does_not_kill_leg_during_85pct_wrapup",
                "passed": leg1_submitted and not leg1_ref_reset,
                "detail": f"leg1_submitted={leg1_submitted} leg1_ref_reset={leg1_ref_reset}",
            }
        )
    finally:
        if srv is not None:
            srv.shutdown()
        shutil.rmtree(root, ignore_errors=True)
    return {"checks": checks}


TOOL_CASES = [
    ("T01_cli_flag_order_shorthand_and_extend", "CLI", case_t01_cli_flag_order_shorthand_and_extend),
    ("T02_check_json_error_contract", "CLI", case_t02_check_json_error_contract),
    ("T03_check_preflight_traps", "CLI/Check", case_t03_check_preflight_traps),
    ("T04_test_judge_debug_and_fixture_ergonomics", "CLI/TestJudge", case_t04_test_judge_debug_and_fixture_ergonomics),
    ("T05_worker_spool_cli_help_and_withdraw_ux", "Worker/Spool", case_t05_worker_spool_cli_help_and_withdraw_ux),
    ("T06_blind_catalog_cross_leg_self_settled_visibility", "Baton/Blind", case_t06_blind_catalog_cross_leg_self_settled_visibility),
    ("T07_init_package_defaults_and_closed_key_catalog", "Scaffold/AntiGaming", case_t07_init_package_defaults_and_closed_key_catalog),
    ("T08_docs_proxy_client_all_providers_and_chunked_retry", "Docs/Skill/Proxy", case_t08_docs_proxy_client_all_providers_and_chunked_retry),
    ("T09_referee_threshold_alignment_and_model_inheritance", "Referee/Prompt", case_t09_referee_threshold_alignment_and_model_inheritance),
    ("T10_wrapup_no_panic_prompt_and_referee_suspension", "Supervisor/Prompt", case_t10_wrapup_no_panic_prompt_and_referee_suspension),
]
