#!/usr/bin/env python3
import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
from pathlib import Path
import shutil
import sys
import time

EVAL_DIR = Path(__file__).resolve().parent
if str(EVAL_DIR) not in sys.path:
    sys.path.insert(0, str(EVAL_DIR))

from env import WT_ROOT, init_env, make_ephemeral_env, sync_back, validate_env
from tier_agent import AGENT_CASES
from tier_tool import TOOL_CASES


def _select_cases(tier: str, selected_ids: list[str] | None):
    entries = []
    if tier in ("tool", "all"):
        for cid, layer, fn in TOOL_CASES:
            entries.append(("tool", cid, layer, fn))
    if tier in ("agent", "all"):
        for cid, layer, fn in AGENT_CASES:
            entries.append(("agent", cid, layer, fn))
    if selected_ids:
        wanted = set(selected_ids)
        entries = [
            e
            for e in entries
            if e[1] in wanted or any(e[1].startswith(w) for w in wanted)
        ]
    return entries


def _execute_one(entry, env_dir: Path, model_cfg: dict, keep_root: Path | None):
    kind, cid, layer, fn = entry
    started = time.monotonic()
    try:
        if kind == "tool":
            raw = fn(env_dir)
        else:
            raw = fn(env_dir, model_cfg, keep_root=keep_root)
        checks = raw.get("checks", [])
        error = None
    except Exception as exc:
        checks = [
            {
                "name": "harness_execution",
                "passed": False,
                "detail": f"{type(exc).__name__}: {exc}",
            }
        ]
        error = str(exc)
    elapsed = round(time.monotonic() - started, 2)
    earned = sum(1 for c in checks if c.get("passed"))
    total = len(checks)
    return {
        "id": cid,
        "tier": kind,
        "layer": layer,
        "passed": total > 0 and earned == total,
        "earned_checks": earned,
        "total_checks": total,
        "seconds": elapsed,
        "error": error,
        "checks": checks,
    }


def cmd_list() -> int:
    for kind, cid, layer, _ in _select_cases("all", None):
        print(f"{cid}\t{kind}\t{layer}")
    return 0


def cmd_init_env(args) -> int:
    smenos_bin = Path(args.smenos_bin) if args.smenos_bin else None
    out = init_env(
        Path(args.dir),
        repo_root=WT_ROOT,
        smenos_bin=smenos_bin,
        overwrite=args.overwrite,
    )
    print(f"eval: initialized editable test environment in {out}")
    return 0


def cmd_sync_back(args) -> int:
    changed = sync_back(Path(args.env), repo_root=WT_ROOT)
    for rel in changed:
        print(f"synced: {rel}")
    if not changed:
        print("eval: no text differences to sync")
    return 0


def cmd_run(args) -> int:
    ephemeral = False
    if args.env:
        env_dir = validate_env(Path(args.env))
    else:
        smenos_bin = Path(args.smenos_bin) if args.smenos_bin else None
        env_dir = make_ephemeral_env(repo_root=WT_ROOT, smenos_bin=smenos_bin)
        ephemeral = True

    keep_root = Path(args.keep_artifacts).resolve() if args.keep_artifacts else None
    if keep_root is not None:
        keep_root.mkdir(parents=True, exist_ok=True)

    model_cfg = {
        "provider": args.provider,
        "account": args.account,
        "model": args.model,
        "api_base": args.api_base,
        "reasoning_effort": args.reasoning_effort,
    }

    cases = _select_cases(args.tier, args.case)
    if not cases:
        if ephemeral:
            shutil.rmtree(env_dir, ignore_errors=True)
        print("eval: no matching cases selected", file=sys.stderr)
        return 2

    results_by_id = {}
    try:
        jobs = max(1, args.jobs)
        with ThreadPoolExecutor(max_workers=jobs) as pool:
            futs = {
                pool.submit(_execute_one, entry, env_dir, model_cfg, keep_root): entry[1]
                for entry in cases
            }
            for fut in as_completed(futs):
                res = fut.result()
                results_by_id[res["id"]] = res
    finally:
        if ephemeral:
            shutil.rmtree(env_dir, ignore_errors=True)

    ordered = [results_by_id[entry[1]] for entry in cases]
    passed_cases = sum(1 for r in ordered if r["passed"])
    total_cases = len(ordered)
    earned_checks = sum(r["earned_checks"] for r in ordered)
    total_checks = sum(r["total_checks"] for r in ordered)
    score_pct = (
        round(100.0 * earned_checks / total_checks, 1)
        if total_checks > 0
        else 0.0
    )

    summary = {
        "score_percent": score_pct,
        "passed_cases": passed_cases,
        "total_cases": total_cases,
        "earned_checks": earned_checks,
        "total_checks": total_checks,
        "tier": args.tier,
        "cases": ordered,
    }

    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        print(
            f"fleet-eval score: {score_pct:.1f}% "
            f"({earned_checks}/{total_checks} checks, {passed_cases}/{total_cases} cases)"
        )
        for r in ordered:
            badge = "PASS" if r["passed"] else "FAIL"
            print(
                f"  [{badge}] {r['id']} ({r['layer']}) "
                f"{r['earned_checks']}/{r['total_checks']} [{r['seconds']:.1f}s]"
            )
            for chk in r["checks"]:
                if not chk["passed"]:
                    print(f"         - FAIL {chk['name']}: {chk['detail']}")

    return 0 if passed_cases == total_cases else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="run_eval.py")
    sub = parser.add_subparsers(dest="cmd", required=True)

    sub.add_parser("list")

    p_init = sub.add_parser("init-env")
    p_init.add_argument("dir")
    p_init.add_argument("--smenos-bin", default=None)
    p_init.add_argument("--overwrite", action="store_true")

    p_sync = sub.add_parser("sync-back")
    p_sync.add_argument("--env", required=True)

    p_run = sub.add_parser("run")
    p_run.add_argument("--env", default=None)
    p_run.add_argument("--smenos-bin", default=None)
    p_run.add_argument(
        "--tier", choices=("tool", "agent", "all"), default="all"
    )
    p_run.add_argument("--case", action="append", default=None)
    p_run.add_argument("--jobs", type=int, default=3)
    p_run.add_argument("--provider", default="anthropic")
    p_run.add_argument("--account", default="anthropic")
    p_run.add_argument("--model", default="claude-sonnet-5-5")
    p_run.add_argument("--api-base", default="http://127.0.0.1:8787/v1")
    p_run.add_argument("--reasoning-effort", default="medium")
    p_run.add_argument("--keep-artifacts", default=None)
    p_run.add_argument("--json", action="store_true")

    args = parser.parse_args(argv)
    if args.cmd == "list":
        return cmd_list()
    if args.cmd == "init-env":
        return cmd_init_env(args)
    if args.cmd == "sync-back":
        return cmd_sync_back(args)
    if args.cmd == "run":
        return cmd_run(args)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
