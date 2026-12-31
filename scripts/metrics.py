#!/usr/bin/env python3
from __future__ import annotations

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import subprocess
import sys

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from check_policy import default_root
import toml_compat as tomllib


def collect_lock_metrics(lock_path: Path) -> tuple[int, dict[str, int]]:
    data = tomllib.loads(lock_path.read_text(encoding="utf-8"))
    packages = data.get("package", [])
    counts = Counter(pkg["name"] for pkg in packages)
    duplicates = {
        name: count
        for name, count in sorted(counts.items())
        if count > 1
    }
    return len(packages), duplicates


def _format_summary_markdown(
    package_count: int,
    max_packages: int,
    duplicates: dict[str, int],
    max_duplicates: int,
    binary_bytes: int | None,
    max_binary_bytes: int | None,
) -> str:
    dup_detail = (
        ", ".join(f"`{name}` ({cnt})" for name, cnt in duplicates.items())
        if duplicates
        else "none"
    )
    rows = [
        "## Build & Dependency Metrics",
        "",
        "| Metric | Value | Ceiling |",
        "|---|---|---|",
    ]
    if binary_bytes is not None and max_binary_bytes is not None:
        mib = binary_bytes / (1024 * 1024)
        max_mib = max_binary_bytes / (1024 * 1024)
        rows.append(
            f"| Release binary (`target/release/smenos`) | {binary_bytes:,} B ({mib:.2f} MiB) | {max_binary_bytes:,} B ({max_mib:.2f} MiB) |"
        )
    rows.append(
        f"| `Cargo.lock` crate count | {package_count} | {max_packages} |"
    )
    rows.append(
        f"| Duplicate crates in `Cargo.lock` | {len(duplicates)} ({dup_detail}) | {max_duplicates} |"
    )
    return "\n".join(rows) + "\n"


def check_metrics(
    root: Path,
    baseline_path: Path,
    release: bool = False,
    summary_path: Path | None = None,
    binary_path: Path | None = None,
) -> list[str]:
    if not baseline_path.is_file():
        return [f"missing baseline file {baseline_path}"]
    lock_path = root / "Cargo.lock"
    if not lock_path.is_file():
        return [f"missing Cargo.lock at {lock_path}"]

    baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
    max_packages = int(baseline["max_cargo_lock_packages"])
    max_duplicates = int(baseline["max_duplicate_crates"])
    allowed_duplicates = {
        str(k): int(v)
        for k, v in baseline.get("duplicate_crates", {}).items()
    }
    max_binary_bytes = int(baseline["max_release_binary_bytes"])

    package_count, duplicates = collect_lock_metrics(lock_path)
    errors = []

    if package_count > max_packages:
        errors.append(
            f"Cargo.lock package count is {package_count}, exceeding ceiling {max_packages}"
        )

    if len(duplicates) > max_duplicates:
        errors.append(
            f"Cargo.lock has {len(duplicates)} duplicate crate(s) ({duplicates}), "
            f"exceeding ceiling {max_duplicates}"
        )
    else:
        for name, count in duplicates.items():
            limit = allowed_duplicates.get(name, 1)
            if count > limit:
                errors.append(
                    f"Cargo.lock duplicate crate {name!r} has {count} versions, exceeding baseline {limit}"
                )

    check_binary = release or binary_path is not None
    binary_bytes = None
    if check_binary:
        target_bin = (
            binary_path
            if binary_path is not None
            else root / "target" / "release" / "smenos"
        )
        if not target_bin.is_file():
            errors.append(f"release binary not found at {target_bin}")
        else:
            ver_res = subprocess.run(
                [str(target_bin), "--version"],
                capture_output=True,
                text=True,
            )
            if ver_res.returncode != 0 or not ver_res.stdout.strip().startswith(
                "smenos "
            ):
                detail = (ver_res.stderr or ver_res.stdout).strip()
                errors.append(
                    f"{target_bin} --version failed (exit {ver_res.returncode}): {detail}"
                )
            binary_bytes = os.path.getsize(target_bin)
            if binary_bytes > max_binary_bytes:
                errors.append(
                    f"release binary size is {binary_bytes} bytes, exceeding ceiling {max_binary_bytes} bytes"
                )

    if summary_path is not None:
        md = _format_summary_markdown(
            package_count=package_count,
            max_packages=max_packages,
            duplicates=duplicates,
            max_duplicates=max_duplicates,
            binary_bytes=binary_bytes,
            max_binary_bytes=max_binary_bytes if check_binary else None,
        )
        summary_path.parent.mkdir(parents=True, exist_ok=True)
        with summary_path.open("a", encoding="utf-8") as handle:
            handle.write(md)

    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="metrics.py")
    parser.add_argument("--root", type=Path, default=None)
    parser.add_argument("--baseline", type=Path, default=None)
    parser.add_argument("--binary", type=Path, default=None)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--summary", type=Path, default=None)
    args = parser.parse_args(argv)
    root = args.root.resolve() if args.root is not None else default_root()
    baseline = (
        args.baseline.resolve()
        if args.baseline is not None
        else root / "scripts" / "baselines" / "metrics.json"
    )
    binary = args.binary.resolve() if args.binary is not None else None
    summary = args.summary.resolve() if args.summary is not None else None
    errors = check_metrics(
        root,
        baseline,
        release=args.release,
        summary_path=summary,
        binary_path=binary,
    )
    if errors:
        for err in errors:
            print(f"metrics: {err}", file=sys.stderr)
        return 1
    print("metrics: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
