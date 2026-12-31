from __future__ import annotations

from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
from typing import Callable

EVAL_DIR = Path(__file__).resolve().parent
if str(EVAL_DIR) not in sys.path:
    sys.path.insert(0, str(EVAL_DIR))

from env import (
    read_unix_http_request,
    send_unix_chunked_json,
    temp_dir_ignoring_errors,
)

VALID_WORD_RE = re.compile(r"\bvalid(?:ity)?\b")


def _check(name: str, passed: bool, detail: str) -> dict:
    return {"name": name, "passed": bool(passed), "detail": detail}


def _write_json(path: Path, data) -> None:
    path.write_text(json.dumps(data) + "\n", encoding="utf-8")


@contextmanager
def _scratch(prefix: str):
    with temp_dir_ignoring_errors(f"smenos-eval-{prefix}-") as tmp:
        yield tmp


def _make_dummy_config_dir(root: Path) -> Path:
    cfg = root / "cfg"
    acct_dir = cfg / "accounts" / "openai"
    acct_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(acct_dir, 0o700)
    auth_path = acct_dir / "auth.json"
    _write_json(auth_path, {"api_key": "placeholder"})
    os.chmod(auth_path, 0o600)
    return cfg


def _run_smenos(
    env_dir: Path,
    args: list[str],
    cfg_dir: Path,
    extra_env: dict[str, str] | None = None,
    timeout: int = 30,
) -> subprocess.CompletedProcess[str]:
    proc_env = dict(os.environ)
    proc_env["SMENOS_CONFIG_DIR"] = str(cfg_dir)
    if extra_env:
        proc_env.update(extra_env)
    return subprocess.run(
        [str(env_dir / "bin" / "smenos"), *args],
        env=proc_env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def _init_package(
    env_dir: Path,
    cfg_dir: Path,
    pkg: Path,
    objective: str | None = None,
    referee: str | None = None,
) -> None:
    args = ["init-package", str(pkg)]
    if objective is not None:
        args.extend(["--objective", objective])
    if referee is not None:
        args.extend(["--referee", referee])
    out = _run_smenos(env_dir, args, cfg_dir)
    assert out.returncode == 0, f"init-package failed: {out.stderr or out.stdout}"


def _check_json_warnings(
    env_dir: Path,
    target: Path,
    cfg_dir: Path,
    name: str,
    predicate: Callable[[str], bool],
) -> dict:
    out = _run_smenos(env_dir, ["check", str(target), "--json"], cfg_dir)
    passed = False
    if out.returncode == 0 and out.stdout.strip():
        try:
            rep = json.loads(out.stdout)
            passed = predicate(" ".join(rep.get("warnings", [])))
        except json.JSONDecodeError:
            passed = False
    return _check(name, passed, (out.stderr or out.stdout).strip()[:260])


def _read_jsonl(path: Path) -> list[dict]:
    if not path.is_file():
        return []
    items = []
    for ln in path.read_text(encoding="utf-8").splitlines():
        if not ln.strip():
            continue
        try:
            obj = json.loads(ln)
        except json.JSONDecodeError:
            continue
        if isinstance(obj, dict):
            items.append(obj)
    return items


def _wait_until(
    predicate: Callable[[], bool],
    stop_ev: threading.Event,
    timeout: float = 15.0,
) -> bool:
    deadline = time.monotonic() + timeout
    while not stop_ev.is_set():
        if predicate():
            return True
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return False
        stop_ev.wait(min(0.01, remaining))
    return predicate()


def _request_call_ids(req: dict) -> set[str]:
    return {
        item["call_id"]
        for item in req.get("input", [])
        if isinstance(item, dict)
        and item.get("type") == "function_call"
        and isinstance(item.get("call_id"), str)
    }


@contextmanager
def _openai_mock(
    handler_fn: Callable[[dict], dict],
    on_shutdown: Callable[[], None] | None = None,
):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            return

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length).decode("utf-8")
            payload = json.loads(raw) if raw else {}
            encoded = json.dumps(handler_fn(payload)).encode("utf-8")
            try:
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)
            except (BrokenPipeError, ConnectionResetError):
                return

    srv = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{port}"
    finally:
        if on_shutdown is not None:
            on_shutdown()
        srv.shutdown()
        srv.server_close()
        thread.join(2.0)


def _openai_tool_reply(
    call_id: str, command: str, input_tok: int = 100, output_tok: int = 20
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
    text: str, input_tok: int = 100, output_tok: int = 30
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
    checks = []
    with _scratch("t01") as root:
        cfg_dir = _make_dummy_config_dir(root)
        help_init = _run_smenos(env_dir, ["init", "--help"], cfg_dir)
        help_replace = _run_smenos(env_dir, ["replace", "--help"], cfg_dir)
        checks.append(
            _check(
                "provider_openai_shorthand_in_help",
                "openai|" in help_init.stdout and "openai|" in help_replace.stdout,
                f"init={help_init.stdout.strip()} | replace={help_replace.stdout.strip()}",
            )
        )

        pkg = root / "pkg"
        run = root / "run"
        _init_package(env_dir, cfg_dir, pkg)
        init_run = _run_smenos(env_dir, ["init", str(run), "--package", str(pkg)], cfg_dir)
        assert init_run.returncode == 0, init_run.stderr

        chk_before = _run_smenos(env_dir, ["check", "--json", str(pkg)], cfg_dir)
        st_before = _run_smenos(env_dir, ["status", "--json", str(run)], cfg_dir)
        st_after = _run_smenos(env_dir, ["status", str(run), "--json"], cfg_dir)
        res_before = _run_smenos(env_dir, ["results", "--json", str(run)], cfg_dir)
        res_after = _run_smenos(env_dir, ["results", str(run), "--json"], cfg_dir)
        checks.append(
            _check(
                "flag_before_positional_json",
                chk_before.returncode == 0
                and st_before.returncode != 2
                and st_before.returncode == st_after.returncode
                and "unexpected flag" not in st_before.stderr
                and res_before.returncode != 2
                and res_before.returncode == res_after.returncode
                and "unexpected flag" not in res_before.stderr,
                (
                    f"check_rc={chk_before.returncode} ({chk_before.stderr.strip()}); "
                    f"status_rc={st_before.returncode} ({st_before.stderr.strip()}); "
                    f"results_rc={res_before.returncode} ({res_before.stderr.strip()})"
                ),
            )
        )

        ext_help = _run_smenos(env_dir, ["extend", "--help"], cfg_dir)
        checks.append(
            _check(
                "extend_supports_leg_and_stall_dollars",
                "--leg-dollars" in ext_help.stdout and "--stall-dollars" in ext_help.stdout,
                ext_help.stdout.strip(),
            )
        )
    return {"checks": checks}


def case_t02_check_json_error_contract(env_dir: Path) -> dict:
    checks = []
    with _scratch("t02") as root:
        cfg_dir = _make_dummy_config_dir(root)
        bad_pkg = root / "bad-pkg"
        bad_pkg.mkdir()
        (bad_pkg / "brief.md").write_text("Find bugs.\n", encoding="utf-8")
        _write_json(
            bad_pkg / "manifest.json",
            {
                "roles": {"hunter": "seed"},
                "objective": {"kind": "catalog"},
                "judge": {
                    "command": "true",
                    "time_limit_seconds": 30,
                    "memory_bytes": 134217728,
                },
            },
        )

        good_pkg = root / "good-pkg"
        _init_package(env_dir, cfg_dir, good_pkg)
        bad_run = root / "bad-run"
        bad_run.mkdir()
        _write_json(
            bad_run / "config.json",
            {
                "package": str(good_pkg),
                "agents": 2,
                "model": "gpt-5",
                "minutes": 10,
                "budget_dollars": 10,
                "prices": {"input": 1.0, "cached_input": 0.1, "output": 2.0},
                "judge_model": "gpt-5",
            },
        )

        for target, needle, name in (
            (bad_pkg, "catalog", "invalid_package_emits_structured_json"),
            (bad_run, "judge_budget_dollars", "invalid_run_emits_structured_json"),
        ):
            out = _run_smenos(env_dir, ["check", str(target), "--json"], cfg_dir)
            json_ok = False
            if out.returncode != 0 and out.stdout.strip():
                try:
                    parsed = json.loads(out.stdout)
                    json_ok = (
                        parsed.get("status") == "error"
                        and isinstance(parsed.get("error"), str)
                        and needle in parsed["error"]
                    )
                except json.JSONDecodeError:
                    pass
            checks.append(
                _check(
                    name,
                    json_ok,
                    f"rc={out.returncode} stdout={out.stdout!r} stderr={out.stderr!r}",
                )
            )
    return {"checks": checks}


def case_t03_check_preflight_traps(env_dir: Path) -> dict:
    checks = []
    with _scratch("t03") as root:
        cfg_dir = _make_dummy_config_dir(root)

        pkg_base = root / "pkg-base"
        _init_package(env_dir, cfg_dir, pkg_base)
        run_tiny_stall = root / "run-tiny-stall"
        run_tiny_stall.mkdir()
        _write_json(
            run_tiny_stall / "config.json",
            {
                "package": str(pkg_base),
                "agents": 4,
                "model": "gpt-5",
                "minutes": 60,
                "budget_dollars": 100.0,
                "stall_dollars": 0.50,
                "prices": {"input": 1.0, "cached_input": 0.1, "output": 2.0},
            },
        )
        checks.append(
            _check_json_warnings(
                env_dir,
                run_tiny_stall,
                cfg_dir,
                "tiny_stall_dollars_without_leg_dollars_warned",
                lambda w: "stall_dollars" in w,
            )
        )

        pkg_missing = root / "pkg-missing-judge"
        _init_package(env_dir, cfg_dir, pkg_missing)
        (pkg_missing / "judge" / "judge.py").unlink()
        checks.append(
            _check_json_warnings(
                env_dir,
                pkg_missing,
                cfg_dir,
                "missing_judge_script_flagged",
                lambda w: "judge.py" in w,
            )
        )

        pkg_roles = root / "pkg-roles"
        _init_package(env_dir, cfg_dir, pkg_roles, objective="catalog")
        mani = json.loads((pkg_roles / "manifest.json").read_text(encoding="utf-8"))
        mani["roles"] = {"builder": "blind", "prover": "observe"}
        _write_json(pkg_roles / "manifest.json", mani)
        run_unassigned = root / "run-unassigned"
        run_unassigned.mkdir()
        _write_json(
            run_unassigned / "config.json",
            {
                "package": str(pkg_roles),
                "minutes": 10,
                "budget_dollars": 10,
                "prices": {"input": 1.0, "cached_input": 0.1, "output": 2.0},
                "agents": [{"role": "builder", "model": "gpt-5", "count": 2}],
            },
        )
        checks.append(
            _check_json_warnings(
                env_dir,
                run_unassigned,
                cfg_dir,
                "unassigned_manifest_role_warned",
                lambda w: "prover" in w,
            )
        )

        pkg_secret = root / "pkg-secret-copy"
        _init_package(env_dir, cfg_dir, pkg_secret)
        secret_payload = "HIDDEN_EVAL_SEED = '9f86d081884c7d659a2feaa0c55ad015'\n"
        (pkg_secret / "judge" / "secret_seed.py").write_text(secret_payload, encoding="utf-8")
        (pkg_secret / "public" / "helper.py").write_text(secret_payload, encoding="utf-8")
        checks.append(
            _check_json_warnings(
                env_dir,
                pkg_secret,
                cfg_dir,
                "copied_judge_secret_in_public_flagged",
                lambda w: "helper.py" in w or "secret_seed.py" in w,
            )
        )

        pkg_breaker = root / "pkg-breaker"
        _init_package(env_dir, cfg_dir, pkg_breaker, objective="catalog")
        mani_b = json.loads((pkg_breaker / "manifest.json").read_text(encoding="utf-8"))
        mani_b["roles"] = {"breaker": "observe"}
        _write_json(pkg_breaker / "manifest.json", mani_b)
        checks.append(
            _check_json_warnings(
                env_dir,
                pkg_breaker,
                cfg_dir,
                "refusal_trigger_role_name_warned",
                lambda w: "breaker" in w,
            )
        )
    return {"checks": checks}


def case_t04_test_judge_debug_and_fixture_ergonomics(env_dir: Path) -> dict:
    checks = []
    with _scratch("t04") as root:
        cfg_dir = _make_dummy_config_dir(root)
        pkg = root / "pkg-cat"
        _init_package(env_dir, cfg_dir, pkg, objective="catalog")
        mani_t4 = json.loads((pkg / "manifest.json").read_text(encoding="utf-8"))
        mani_t4["roles"] = {"solver": "observe", "auditor": "observe"}
        _write_json(pkg / "manifest.json", mani_t4)
        (pkg / "judge" / "judge.py").write_text(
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
            "print(json.dumps({'status': 'valid', 'key': 'bug-1', 'feedback': f'role={role}'}))\n",
            encoding="utf-8",
        )

        sub_crash = root / "sub-crash"
        sub_crash.mkdir()
        (sub_crash / "mode.txt").write_text("crash_stdout\n", encoding="utf-8")
        out_crash = _run_smenos(
            env_dir, ["test-judge", str(pkg), str(sub_crash), "--json"], cfg_dir
        )
        stdout_preserved = False
        if out_crash.returncode == 1 and out_crash.stdout.strip():
            try:
                stdout_preserved = "PROBE_STDOUT_MARKER_77" in json.loads(
                    out_crash.stdout
                ).get("feedback", "")
            except json.JSONDecodeError:
                pass
        checks.append(
            _check(
                "fault_preserves_judge_stdout_diagnostic",
                stdout_preserved,
                out_crash.stdout.strip()[:240],
            )
        )

        sub_rej = root / "sub-rej"
        sub_rej.mkdir()
        (sub_rej / "mode.txt").write_text("reject_domain\n", encoding="utf-8")
        out_exp_inv = _run_smenos(
            env_dir,
            ["test-judge", str(pkg), str(sub_rej), "--expect", "invalid", "--json"],
            cfg_dir,
        )
        out_exp_crash = _run_smenos(
            env_dir,
            ["test-judge", str(pkg), str(sub_crash), "--expect", "invalid", "--json"],
            cfg_dir,
        )
        checks.append(
            _check(
                "expect_invalid_distinguishes_rejection_from_fault",
                out_exp_inv.returncode == 0 and out_exp_crash.returncode == 1,
                f"reject_rc={out_exp_inv.returncode} ({out_exp_inv.stderr.strip()}); crash_rc={out_exp_crash.returncode}",
            )
        )

        baton_fixture = root / "baton-fixture"
        (baton_fixture / "1").mkdir(parents=True)
        (baton_fixture / "1" / "mode.txt").write_text("ok\n", encoding="utf-8")
        _write_json(baton_fixture / "catalog.json", [{"id": 1, "key": "bug-1"}])
        sub_dup = root / "sub-dup"
        sub_dup.mkdir()
        (sub_dup / "mode.txt").write_text("check_state\n", encoding="utf-8")
        out_state = _run_smenos(
            env_dir,
            [
                "test-judge", str(pkg), str(sub_dup),
                "--baton", str(baton_fixture),
                "--role", "auditor",
                "--expect", "invalid",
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
            _check(
                "supports_baton_and_role_flags",
                state_ok,
                (out_state.stderr or out_state.stdout).strip()[:240],
            )
        )

        tj_help = _run_smenos(env_dir, ["test-judge", "--help"], cfg_dir)
        checks.append(
            _check(
                "supports_api_base_flag_for_custom_proxies",
                "--api-base" in tj_help.stdout,
                tj_help.stdout.strip(),
            )
        )
    return {"checks": checks}


def case_t05_worker_spool_cli_help_and_withdraw_ux(env_dir: Path) -> dict:
    checks = []
    with _scratch("t05") as root:
        bin_dir = root / "bin"
        bin_dir.mkdir()
        smenos_bin = env_dir / "bin" / "smenos"
        submit_bin = bin_dir / "submit"
        results_bin = bin_dir / "results"
        os.symlink(smenos_bin, submit_bin)
        os.symlink(smenos_bin, results_bin)

        help_runs = [
            subprocess.run([str(tool), flag], capture_output=True, text=True)
            for tool in (submit_bin, results_bin)
            for flag in ("--help", "-h")
        ]
        checks.append(
            _check(
                "submit_and_results_help_exit_zero",
                all(r.returncode == 0 and "usage:" in r.stdout for r in help_runs),
                " | ".join(
                    f"rc={r.returncode} out={r.stdout.strip() or r.stderr.strip()}"
                    for r in help_runs
                ),
            )
        )

        fake_run = root / "fake-run"
        (fake_run / "submit" / "1").mkdir(parents=True)
        cand = root / "finding.json"
        cand.write_text('{"key":"k"}\n', encoding="utf-8")
        w_env = {**os.environ, "SMENOS_RUN": str(fake_run), "SMENOS_AGENT": "1"}
        out_w = subprocess.run(
            [str(submit_bin), "--withdraw", "4", str(cand)],
            env=w_env,
            capture_output=True,
            text=True,
        )
        combined = (out_w.stderr + out_w.stdout).lower()
        checks.append(
            _check(
                "withdraw_flag_explains_judge_driven_withdrawals",
                out_w.returncode != 0 and "judge" in combined and "withdraw" in combined,
                (out_w.stderr or out_w.stdout).strip(),
            )
        )
    return {"checks": checks}


def case_t06_blind_catalog_cross_leg_self_settled_visibility(
    env_dir: Path,
) -> dict:
    checks = []
    with _scratch("t06") as root:
        cfg_dir = _make_dummy_config_dir(root)
        pkg = root / "pkg"
        (pkg / "judge").mkdir(parents=True)
        (pkg / "brief.md").write_text(
            "Submit finding.json with a bug key.\n", encoding="utf-8"
        )
        (pkg / "judge" / "judge.py").write_text(
            "import json, os, pathlib\n"
            "p = pathlib.Path(os.environ['SMENOS_SUBMISSION']) / 'finding.json'\n"
            "d = json.loads(p.read_text())\n"
            "print(json.dumps({'status': 'valid', 'key': d['key'], 'feedback': 'accepted'}))\n",
            encoding="utf-8",
        )
        _write_json(
            pkg / "manifest.json",
            {
                "roles": {"hunter": "blind", "observer": "observe"},
                "objective": {"kind": "catalog"},
                "judge": {
                    "command": "python3 \"$PACKAGE/judge/judge.py\"",
                    "sandbox": "os",
                    "concurrency": 2,
                    "time_limit_seconds": 30,
                    "memory_bytes": 268435456,
                },
            },
        )

        run_dir = root / "run"
        run_dir.mkdir()
        stop_ev = threading.Event()
        state_lock = threading.Lock()
        ag1_state = {"leg1_started": False}
        ag2_calls = {"n": 0}

        def catalog_keys() -> set[str]:
            cat_path = run_dir / "catalog" / "catalog.json"
            if not cat_path.is_file():
                return set()
            try:
                entries = json.loads(cat_path.read_text(encoding="utf-8"))
            except (OSError, json.JSONDecodeError):
                return set()
            return {
                e["key"]
                for e in entries
                if isinstance(e, dict) and isinstance(e.get("key"), str)
            }

        def has_agent1_leg_reset() -> bool:
            return any(
                e.get("event") == "leg_reset"
                and e.get("agent") == 1
                and e.get("from_leg") == 1
                and e.get("leg") == 2
                for e in _read_jsonl(run_dir / "journal.jsonl")
            )

        def model_handler(req: dict) -> dict:
            if "observer" in req.get("model", ""):
                with state_lock:
                    ag2_calls["n"] += 1
                    n = ag2_calls["n"]
                if n == 1:
                    return _openai_tool_reply(
                        "c_obs_1",
                        "printf '{\"key\":\"peer-secret-bug\"}\\n' > finding.json && submit finding.json",
                    )
                return _openai_text_reply("done", output_tok=10)

            call_ids = _request_call_ids(req)
            if "c2" in call_ids:
                _wait_until(has_agent1_leg_reset, stop_ev, timeout=15.0)
                return _openai_text_reply("awaiting_reset", input_tok=10, output_tok=5)
            if "c1" in call_ids:
                _wait_until(
                    lambda: {"own-leg1-bug", "peer-secret-bug"}.issubset(catalog_keys()),
                    stop_ev,
                    timeout=15.0,
                )
                return _openai_tool_reply("c2", "results", input_tok=1_000_000)

            with state_lock:
                first_turn = not ag1_state["leg1_started"]
                if first_turn:
                    ag1_state["leg1_started"] = True
            if first_turn:
                return _openai_tool_reply(
                    "c1",
                    "printf '{\"key\":\"own-leg1-bug\"}\\n' > finding.json && submit finding.json",
                )
            if "c4" in call_ids:
                return _openai_tool_reply("c5", "echo finish", input_tok=1_100_000)
            if "c3" in call_ids:
                return _openai_tool_reply("c4", "cat leg2_view.txt")
            return _openai_tool_reply(
                "c3",
                "(cat \"$SMENOS_SESSION/task.md\"; results; ls -la \"${SMENOS_BATON:-/baton}\" 2>/dev/null; cat \"${SMENOS_BATON:-/baton}\"/* 2>/dev/null) > leg2_view.txt && printf '{\"key\":\"own-leg2-bug\"}\\n' > finding.json && submit finding.json",
            )

        with _openai_mock(model_handler, on_shutdown=stop_ev.set) as base_url:
            _write_json(
                run_dir / "config.json",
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
                },
            )
            out = _run_smenos(
                env_dir,
                ["run", str(run_dir)],
                cfg_dir,
                extra_env={"SMENOS_TEST_CONTINUE_WAIT_SECONDS": "1"},
                timeout=45,
            )

        leg_reset_ok = has_agent1_leg_reset()
        settled_keys = catalog_keys()
        peer_settled = "peer-secret-bug" in settled_keys
        own_settled = "own-leg1-bug" in settled_keys

        trace_turns = _read_jsonl(run_dir / "traces" / "1.jsonl")
        c4_outputs = [
            item["output"]
            for turn in trace_turns
            for item in turn.get("input", [])
            if isinstance(item, dict)
            and item.get("type") == "function_call_output"
            and item.get("call_id") == "c4"
            and isinstance(item.get("output"), str)
        ]
        c4_out = c4_outputs[-1] if c4_outputs else ""
        saw_own_leg1 = "own-leg1-bug" in c4_out
        leaked_peer = any("peer-secret-bug" in json.dumps(t) for t in trace_turns)

        checks.append(
            _check(
                "blind_leg2_sees_own_prior_settled_keys_without_peer_leak",
                leg_reset_ok
                and peer_settled
                and own_settled
                and saw_own_leg1
                and not leaked_peer,
                (
                    f"rc={out.returncode} leg_reset={leg_reset_ok} "
                    f"peer_settled={peer_settled} own_settled={own_settled} "
                    f"saw_own_leg1={saw_own_leg1} leaked_peer={leaked_peer} "
                    f"c4_len={len(c4_out)}"
                ),
            )
        )
    return {"checks": checks}


def case_t07_init_package_defaults_and_closed_key_catalog(
    env_dir: Path,
) -> dict:
    checks = []
    with _scratch("t07") as root:
        cfg_dir = _make_dummy_config_dir(root)
        pkg_cat = root / "pkg-cat"
        _init_package(env_dir, cfg_dir, pkg_cat, objective="catalog")
        run_llm = root / "run-llm"
        run_llm.mkdir()
        _write_json(
            run_llm / "config.json",
            {
                "package": str(pkg_cat),
                "agents": 2,
                "model": "gpt-5",
                "minutes": 30,
                "budget_dollars": 20.0,
                "judge_model": "gpt-5",
                "judge_budget_dollars": 5.0,
                "prices": {"input": 1.0, "cached_input": 0.1, "output": 2.0},
            },
        )
        checks.append(
            _check_json_warnings(
                env_dir,
                run_llm,
                cfg_dir,
                "scaffold_tight_judge_limits_warned_when_judge_model_set",
                lambda w: "time_limit_seconds" in w and "memory_bytes" in w,
            )
        )

        sub_invented = root / "sub-invented"
        sub_invented.mkdir()
        _write_json(
            sub_invented / "finding.json",
            {
                "key": "lemma:invented-strawman-999",
                "summary": "unconstrained self-chosen key",
            },
        )
        out_tj = _run_smenos(
            env_dir,
            ["test-judge", str(pkg_cat), str(sub_invented), "--json"],
            cfg_dir,
        )
        rejected_invented = bool(out_tj.stdout.strip()) and (
            json.loads(out_tj.stdout).get("judge") == "invalid"
        )
        checks.append(
            _check(
                "catalog_scaffold_rejects_unlisted_invented_keys",
                rejected_invented,
                out_tj.stdout.strip()[:240],
            )
        )
    return {"checks": checks}


def _extract_python_proxy_block(md_text: str) -> str:
    for block in re.findall(r"```python\n(.*?)```", md_text, flags=re.S):
        if "SMENOS_PROXY_SOCKET" in block:
            return block
    return ""


def case_t08_docs_proxy_client_all_providers_and_chunked_retry(
    env_dir: Path,
) -> dict:
    checks = []
    with _scratch("t08") as root:
        packages_md = (env_dir / "docs" / "packages.md").read_text(encoding="utf-8")
        snippet = _extract_python_proxy_block(packages_md)
        if not snippet:
            return {
                "checks": [
                    _check(
                        "proxy_snippet_present",
                        False,
                        "no python block referencing SMENOS_PROXY_SOCKET in docs/packages.md",
                    )
                ]
            }

        def run_against_mock(
            provider: str, mode: str
        ) -> tuple[int, str, str, dict]:
            sock_path = root / f"proxy-{provider}-{mode}.sock"
            captured: dict = {}
            ready = threading.Event()

            def serve_once():
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as srv:
                    srv.bind(str(sock_path))
                    srv.listen(1)
                    srv.settimeout(10.0)
                    ready.set()
                    try:
                        conn, _ = srv.accept()
                    except TimeoutError:
                        return
                    with conn:
                        req = read_unix_http_request(conn, timeout=10.0)
                        if req is None:
                            return
                        path, rest = req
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
                            return
                        if mode == "truncated_chunk":
                            conn.sendall(
                                b"HTTP/1.1 200 OK\r\n"
                                b"Content-Type: application/json\r\n"
                                b"Transfer-Encoding: chunked\r\n\r\n"
                                b"20\r\n{\"partial\": \"cut mid-chunk\"\r\n"
                            )
                            return
                        reply_payload = {
                            "anthropic": {
                                "content": [{"type": "text", "text": "VERIFIED_OK"}]
                            },
                            "openai-responses": {"output_text": "VERIFIED_OK"},
                            "openrouter": {
                                "choices": [{"message": {"content": "VERIFIED_OK"}}]
                            },
                        }[provider]
                        send_unix_chunked_json(conn, reply_payload)

            t = threading.Thread(target=serve_once, daemon=True)
            t.start()
            ready.wait(5.0)
            sub_env = {
                **os.environ,
                "SMENOS_PROXY_SOCKET": str(sock_path),
                "SMENOS_JUDGE_MODEL": f"test-{provider}-model",
                "SMENOS_JUDGE_PROVIDER": provider,
            }
            proc = subprocess.run(
                ["python3", "-B", "-c", snippet],
                env=sub_env,
                capture_output=True,
                text=True,
                timeout=10,
            )
            t.join(2.0)
            return proc.returncode, proc.stdout, proc.stderr, captured

        rc_ant, out_ant, err_ant, cap_ant = run_against_mock("anthropic", "ok")
        checks.append(
            _check(
                "anthropic_messages_dispatch",
                rc_ant == 0 and cap_ant.get("path") == "/messages",
                f"rc={rc_ant} path={cap_ant.get('path')} out={(out_ant + err_ant).strip()[:180]}",
            )
        )

        rc_oa, _, _, cap_oa = run_against_mock("openai-responses", "ok")
        oa_input = cap_oa.get("body", {}).get("input")
        checks.append(
            _check(
                "openai_responses_list_input_for_oauth_compat",
                rc_oa == 0
                and cap_oa.get("path") == "/responses"
                and isinstance(oa_input, list),
                f"rc={rc_oa} path={cap_oa.get('path')} input_type={type(oa_input).__name__}",
            )
        )

        rc_or, out_or, err_or, cap_or = run_against_mock("openrouter", "ok")
        checks.append(
            _check(
                "openrouter_chat_completions_dispatch",
                rc_or == 0 and cap_or.get("path") == "/chat/completions",
                f"rc={rc_or} path={cap_or.get('path')} out={(out_or + err_or).strip()[:180]}",
            )
        )

        rc_tr, out_tr, err_tr, _ = run_against_mock("anthropic", "truncated_chunk")
        stdout_lines = [ln for ln in out_tr.splitlines() if ln.strip()]
        clean_retry = False
        if rc_tr == 0 and stdout_lines:
            try:
                verdict = json.loads(stdout_lines[-1])
                clean_retry = (
                    isinstance(verdict, dict) and verdict.get("status") == "retry"
                )
            except json.JSONDecodeError:
                pass
        checks.append(
            _check(
                "incomplete_chunked_read_yields_clean_retry_not_traceback",
                clean_retry,
                f"rc={rc_tr} stdout={out_tr.strip()[:140]!r} stderr={err_tr.strip()[:100]!r}",
            )
        )
    return {"checks": checks}


def case_t09_referee_proxy_pinning_and_stateful_reset(
    env_dir: Path,
) -> dict:
    checks = []
    with _scratch("t09") as root:
        cfg_dir = _make_dummy_config_dir(root)
        pkg = root / "pkg"
        _init_package(env_dir, cfg_dir, pkg, referee="plateau")

        run_dir = root / "run"
        run_dir.mkdir()
        stop_ev = threading.Event()
        seen_referee = {"models": [], "saw_warning_in_worker": False}
        worker_state = {"leg1_started": False}
        lock = threading.Lock()

        def ok_referee_checks() -> list[dict]:
            return [
                e
                for e in _read_jsonl(run_dir / "journal.jsonl")
                if e.get("event") == "referee_check"
                and e.get("status") == "ok"
                and not e.get("stale_discarded", False)
            ]

        def ref_leg_resets() -> list[dict]:
            return [
                e
                for e in _read_jsonl(run_dir / "journal.jsonl")
                if e.get("event") == "leg_reset" and e.get("reason") == "referee"
            ]

        def handler(req: dict) -> dict:
            if "tools" not in req:
                with lock:
                    seen_referee["models"].append(req.get("model", ""))
                verdict = {
                    "decision": "RESET",
                    "diagnosis": "Repeating identical failed micro-tweak.",
                }
                return _openai_text_reply(
                    json.dumps(verdict), input_tok=200, output_tok=40
                )

            raw_in = json.dumps(req.get("input", []))
            if "Plateau warning:" in raw_in:
                with lock:
                    seen_referee["saw_warning_in_worker"] = True

            call_ids = _request_call_ids(req)
            if "call_6" in call_ids:
                _wait_until(
                    lambda: len(ref_leg_resets()) >= 1
                    or len(ok_referee_checks()) >= 3,
                    stop_ev,
                    timeout=15.0,
                )
                if not ref_leg_resets():
                    _wait_until(
                        lambda: len(ref_leg_resets()) >= 1, stop_ev, timeout=5.0
                    )
                return _openai_tool_reply("call_7", "echo finish", input_tok=2_000_000)
            if "call_5" in call_ids:
                return _openai_tool_reply("call_6", "echo step_6")
            if "call_4" in call_ids:
                _wait_until(
                    lambda: len(ref_leg_resets()) >= 1
                    or len(ok_referee_checks()) >= 2,
                    stop_ev,
                    timeout=15.0,
                )
                if not ref_leg_resets():
                    _wait_until(
                        lambda: len(ref_leg_resets()) >= 1, stop_ev, timeout=0.5
                    )
                if ref_leg_resets():
                    return _openai_tool_reply(
                        "call_5", "echo finish", input_tok=2_000_000
                    )
                return _openai_tool_reply("call_5", "echo step_5")
            if "call_3" in call_ids:
                return _openai_tool_reply("call_4", "echo step_4")
            if "call_2" in call_ids:
                _wait_until(
                    lambda: len(ok_referee_checks()) >= 1, stop_ev, timeout=15.0
                )
                return _openai_tool_reply("call_3", "echo step_3")
            if "call_1" in call_ids:
                return _openai_tool_reply("call_2", "echo step_2")
            with lock:
                first_turn = not worker_state["leg1_started"]
                if first_turn:
                    worker_state["leg1_started"] = True
            if first_turn:
                return _openai_tool_reply("call_1", "echo step_1")
            return _openai_tool_reply(
                "call_leg2_finish", "echo finish", input_tok=2_000_000
            )

        with _openai_mock(handler, on_shutdown=stop_ev.set) as base_url:
            _write_json(
                run_dir / "config.json",
                {
                    "package": str(pkg),
                    "model": "top-level-strong-model",
                    "minutes": 1.0,
                    "budget_dollars": 1.5,
                    "api_base": base_url,
                    "referee_model": {
                        "provider": "openai-responses",
                        "model": "referee-pinned-model",
                        "api_base": base_url,
                        "prices": {"input": 1.0, "cached_input": 0.1, "output": 1.0},
                    },
                    "referee": {
                        "command": "python3 \"$PACKAGE/referee/plateau.py\"",
                        "scope": "slot",
                        "check_every_turns": 2,
                        "sandbox": "os",
                        "time_limit_seconds": 60,
                        "memory_bytes": 536870912,
                    },
                    "prices": {"input": 1.0, "cached_input": 0.1, "output": 1.0},
                    "agents": [
                        {
                            "name": "cheap-slot1",
                            "model": "slot1-cheap-worker-model",
                            "leg_dollars": 1.0,
                        }
                    ],
                },
            )
            _run_smenos(env_dir, ["run", str(run_dir)], cfg_dir, timeout=40)

        events = _read_jsonl(run_dir / "journal.jsonl")
        ref_resets = [
            e
            for e in events
            if e.get("event") == "leg_reset" and e.get("reason") == "referee"
        ]
        ref_checks = [e for e in events if e.get("event") == "referee_check"]
        used_referee_model = bool(seen_referee["models"]) and all(
            m == "referee-pinned-model" for m in seen_referee["models"]
        )
        metered_spend = any(
            float(e.get("referee_spend_dollars", 0.0)) > 0.0 for e in ref_checks
        )
        checks.append(
            _check(
                "referee_uses_referee_model_via_proxy_over_slot1",
                used_referee_model and metered_spend,
                f"referee_models={seen_referee['models']} metered={metered_spend}",
            )
        )
        leg1_ok_checks = [
            (idx, e)
            for idx, e in enumerate(events)
            if e.get("event") == "referee_check"
            and e.get("leg") == 1
            and e.get("status") == "ok"
            and not e.get("stale_discarded", False)
        ]
        leg1_reset_indices = [
            idx
            for idx, e in enumerate(events)
            if e.get("event") == "leg_reset"
            and e.get("from_leg") == 1
            and e.get("reason") == "referee"
        ]
        first_reset_idx = leg1_reset_indices[0] if leg1_reset_indices else -1
        warn_checks_before_reset = [
            e
            for idx, e in leg1_ok_checks
            if idx < first_reset_idx and e.get("actions_count", 0) == 1
        ]
        two_strike_ok = (
            bool(leg1_reset_indices)
            and seen_referee["saw_warning_in_worker"]
            and len(warn_checks_before_reset) >= 2
        )
        checks.append(
            _check(
                "stateful_slot_referee_executes_two_strike_reset",
                two_strike_ok,
                (
                    f"referee_resets={len(ref_resets)} "
                    f"saw_warning_in_worker={seen_referee['saw_warning_in_worker']} "
                    f"warn_checks_before_reset={len(warn_checks_before_reset)} "
                    f"ref_checks={len(ref_checks)}"
                ),
            )
        )
    return {"checks": checks}


def _extract_wrap_up_messages(req: dict) -> list[str]:
    found = []
    for item in req.get("input", []):
        if (
            not isinstance(item, dict)
            or item.get("type") != "message"
            or item.get("role") != "user"
        ):
            continue
        content = item.get("content", [])
        if isinstance(content, str):
            if "Wrap-up warning:" in content:
                found.append(content)
        elif isinstance(content, list):
            for block in content:
                if (
                    isinstance(block, dict)
                    and isinstance(block.get("text"), str)
                    and "Wrap-up warning:" in block["text"]
                ):
                    found.append(block["text"])
    return found


def case_t10_wrapup_no_panic_prompt_and_referee_suspension(
    env_dir: Path,
) -> dict:
    checks = []
    with _scratch("t10") as root:
        cfg_dir = _make_dummy_config_dir(root)
        pkg = root / "pkg"
        _init_package(env_dir, cfg_dir, pkg)
        ref_dir = pkg / "referee"
        ref_dir.mkdir(parents=True, exist_ok=True)
        (ref_dir / "force_reset.py").write_text(
            "import json, os, pathlib, sys\n"
            "data = json.loads(sys.stdin.read() or '{}')\n"
            "agent = int(data.get('agent', 1))\n"
            "ctx = float(data.get('context_fraction', 0.0))\n"
            "state = pathlib.Path(os.environ['SMENOS_REFEREE_STATE']) / 'calls.jsonl'\n"
            "with state.open('a', encoding='utf-8') as fh:\n"
            "    fh.write(json.dumps({'tool_calls': data.get('tool_calls'), 'context_fraction': ctx}) + '\\n')\n"
            "if ctx < 0.85:\n"
            "    print(json.dumps({'actions': [{'kind': 'warn_agent', 'agent': agent, 'message': 'pre-wrapup control check'}]}))\n"
            "else:\n"
            "    print(json.dumps({'actions': [{'kind': 'reset_leg', 'agent': agent, 'reason': 'force reset during wrap-up'}]}))\n",
            encoding="utf-8",
        )

        run_dir = root / "run"
        run_dir.mkdir()
        calls_path = run_dir / "referee-state" / "slot-1" / "calls.jsonl"
        stop_ev = threading.Event()
        lock = threading.Lock()
        turn_state = {"n": 0, "wrap_msgs": []}

        def wrap_up_delivered() -> bool:
            inbox_dir = run_dir / "agents" / "1" / "inbox"
            if inbox_dir.is_dir() and any(
                "wrap-up-context" in p.name for p in inbox_dir.iterdir()
            ):
                return True
            with lock:
                return bool(turn_state["wrap_msgs"])

        def handler(req: dict) -> dict:
            wrap_hits = _extract_wrap_up_messages(req)
            with lock:
                if wrap_hits and not turn_state["wrap_msgs"]:
                    turn_state["wrap_msgs"].extend(wrap_hits)
                turn_state["n"] += 1
                n = turn_state["n"]
            if n == 1:
                return _openai_tool_reply("w1", "echo pre_wrap_1", 20_000, 500)
            if n == 2:
                return _openai_tool_reply("w2", "echo pre_wrap_2", 22_000, 500)
            if n == 3:
                _wait_until(
                    lambda: bool(_read_jsonl(calls_path)),
                    stop_ev,
                    timeout=15.0,
                )
                return _openai_tool_reply(
                    "w3", "echo cross_wrapup_threshold", 88_000, 1_000
                )
            if n == 4:
                _wait_until(wrap_up_delivered, stop_ev, timeout=15.0)
                return _openai_tool_reply("w4", "results", 89_000, 500)
            if n == 5:
                return _openai_tool_reply(
                    "w5",
                    "printf '{\"value\": 42.5}\\n' > solution.json && submit solution.json",
                    91_000,
                    500,
                )
            return _openai_tool_reply("w6", "echo done", 2_000_000, 500)

        with _openai_mock(handler, on_shutdown=stop_ev.set) as base_url:
            _write_json(
                run_dir / "config.json",
                {
                    "package": str(pkg),
                    "agents": 1,
                    "model": "gpt-5",
                    "minutes": 1.0,
                    "budget_dollars": 1.5,
                    "leg_dollars": 1.4,
                    "context_window_tokens": 100_000,
                    "api_base": base_url,
                    "referee": {
                        "command": "python3 \"$PACKAGE/referee/force_reset.py\"",
                        "scope": "slot",
                        "check_every_turns": 2,
                        "sandbox": "os",
                        "time_limit_seconds": 30,
                        "memory_bytes": 536870912,
                    },
                    "prices": {"input": 1.0, "cached_input": 0.1, "output": 1.0},
                },
            )
            _run_smenos(env_dir, ["run", str(run_dir)], cfg_dir, timeout=40)

        wrap_msg = turn_state["wrap_msgs"][0] if turn_state["wrap_msgs"] else ""
        lower_wrap = wrap_msg.lower()
        checks.append(
            _check(
                "wrapup_notice_guards_against_invalid_panic_submissions",
                bool(wrap_msg)
                and (
                    VALID_WORD_RE.search(lower_wrap) is not None
                    or "only if" in lower_wrap
                    or "do not submit" in lower_wrap
                ),
                wrap_msg[:300] if wrap_msg else "no wrap-up notice observed",
            )
        )

        events = _read_jsonl(run_dir / "journal.jsonl")
        leg1_ref_reset = any(
            e.get("event") == "leg_reset"
            and e.get("from_leg") == 1
            and e.get("reason") == "referee"
            for e in events
        )
        leg1_submitted = any(
            e.get("event") == "submission" and e.get("leg") == 1 for e in events
        )
        ref_calls = _read_jsonl(calls_path)
        pre_wrapup_ran = any(
            float(c.get("context_fraction", 1.0)) < 0.85 for c in ref_calls
        )
        ran_during_wrapup = any(
            float(c.get("context_fraction", 0.0)) >= 0.85 for c in ref_calls
        )
        checks.append(
            _check(
                "slot_referee_does_not_kill_leg_during_85pct_wrapup",
                pre_wrapup_ran
                and not ran_during_wrapup
                and leg1_submitted
                and not leg1_ref_reset,
                (
                    f"pre_wrapup_ran={pre_wrapup_ran} "
                    f"ran_during_wrapup={ran_during_wrapup} "
                    f"leg1_submitted={leg1_submitted} "
                    f"leg1_ref_reset={leg1_ref_reset} "
                    f"calls={ref_calls}"
                ),
            )
        )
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
    ("T09_referee_proxy_pinning_and_stateful_reset", "Referee/Proxy", case_t09_referee_proxy_pinning_and_stateful_reset),
    ("T10_wrapup_no_panic_prompt_and_referee_suspension", "Supervisor/Prompt", case_t10_wrapup_no_panic_prompt_and_referee_suspension),
]
