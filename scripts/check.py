#!/usr/bin/env python3
from __future__ import annotations

import argparse
import os
from pathlib import Path
import subprocess
import sys
import time

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from check_policy import default_root

WORKSPACE_TRIGGERS = {
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "clippy.toml",
}


def changed_files(root: Path) -> set[str] | None:
    touched = set()
    for cmd in (
        [
            "git",
            "-C",
            str(root),
            "diff",
            "--no-renames",
            "--name-only",
            "HEAD",
        ],
        [
            "git",
            "-C",
            str(root),
            "ls-files",
            "--others",
            "--exclude-standard",
        ],
    ):
        res = subprocess.run(cmd, capture_output=True, text=True)
        if res.returncode != 0:
            return None
        for line in res.stdout.splitlines():
            if line.strip():
                touched.add(line.strip())

    base = None
    for base_ref in ("origin/main", "main"):
        mb = subprocess.run(
            ["git", "-C", str(root), "merge-base", "HEAD", base_ref],
            capture_output=True,
            text=True,
        )
        if mb.returncode == 0 and mb.stdout.strip():
            base = mb.stdout.strip()
            break

    if base is None:
        return None

    diff = subprocess.run(
        [
            "git",
            "-C",
            str(root),
            "diff",
            "--no-renames",
            "--name-only",
            f"{base}...HEAD",
        ],
        capture_output=True,
        text=True,
    )
    if diff.returncode != 0:
        return None
    for line in diff.stdout.splitlines():
        if line.strip():
            touched.add(line.strip())

    return touched


def select_test_packages(touched: set[str] | None) -> list[str]:
    if touched is None:
        return ["agent", "smenos"]
    want_agent = False
    want_smenos = False
    for rel in touched:
        if rel in WORKSPACE_TRIGGERS:
            return ["agent", "smenos"]
        if rel.startswith("crates/agent/tests/"):
            want_agent = True
        elif rel.startswith("crates/agent/"):
            want_agent = True
            want_smenos = True
        elif (
            rel.startswith("crates/smenos/")
            or (rel.startswith("eval/") and rel.endswith(".py"))
            or (rel.startswith("docs/") and rel.endswith(".md"))
        ):
            want_smenos = True

    packages = []
    if want_agent:
        packages.append("agent")
    if want_smenos:
        packages.append("smenos")
    return packages


def _wrap_cgroup_scope(cmd: list[str]) -> list[str]:
    if os.environ.get("SMENOS_CHECK_SCOPED") == "1":
        return cmd
    try:
        probe = subprocess.run(
            ["systemd-run", "--user", "--scope", "--quiet", "--collect", "/bin/true"],
            capture_output=True,
        )
    except OSError:
        return cmd
    if probe.returncode != 0:
        return cmd
    return [
        "systemd-run",
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "-p",
        "MemoryMax=6G",
        "-p",
        "MemorySwapMax=512M",
        "-p",
        "TasksMax=4096",
        "-E",
        "SMENOS_CHECK_SCOPED=1",
        *cmd,
    ]


def _run_step(name: str, cmd: list[str], cwd: Path) -> bool:
    t0 = time.monotonic()
    proc = subprocess.run(
        cmd,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    elapsed = time.monotonic() - t0
    if proc.returncode == 0:
        print(f"{name:<14}  pass  {elapsed:.1f}s", flush=True)
        return True
    print(f"{name:<14}  fail  {elapsed:.1f}s", flush=True)
    if proc.stdout:
        sys.stderr.write(proc.stdout)
        if not proc.stdout.endswith("\n"):
            sys.stderr.write("\n")
    return False


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="check.py")
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--lint-only", action="store_true")
    group.add_argument("--full", action="store_true")
    parser.add_argument("--root", type=Path, default=None)
    args = parser.parse_args(argv)
    root = args.root.resolve() if args.root is not None else default_root()

    py = sys.executable
    root_args = ["--root", str(root)]
    static_steps = [
        ("policy", [py, "-B", "scripts/check_policy.py", *root_args]),
        ("boundaries", [py, "-B", "scripts/check_boundaries.py", *root_args]),
        ("surface", [py, "-B", "scripts/check_surface.py", *root_args]),
        ("test-sleeps", [py, "-B", "scripts/check_test_sleeps.py", *root_args]),
        (
            "script-tests",
            [
                py,
                "-B",
                "-m",
                "unittest",
                "discover",
                "-s",
                "scripts/tests",
                "-p",
                "test_*.py",
            ],
        ),
        ("fmt", ["cargo", "fmt", "--all", "--check"]),
        (
            "clippy",
            [
                "cargo",
                "clippy",
                "--workspace",
                "--all-targets",
                "--all-features",
                "--locked",
                "--",
                "-D",
                "warnings",
            ],
        ),
    ]

    for name, cmd in static_steps:
        if not _run_step(name, cmd, root):
            return 1

    if args.lint_only:
        return 0

    if args.full:
        if not _run_step(
            "test",
            _wrap_cgroup_scope(["cargo", "test", "--workspace", "--locked"]),
            root,
        ):
            return 1
        return 0

    packages = select_test_packages(changed_files(root))
    for pkg in packages:
        if not _run_step(
            f"test-{pkg}",
            _wrap_cgroup_scope(["cargo", "test", "-p", pkg, "--locked"]),
            root,
        ):
            return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
