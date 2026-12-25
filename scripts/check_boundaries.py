#!/usr/bin/env python3
import argparse
import json
from pathlib import Path
import subprocess
import sys

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from check_policy import lex_rust, parse_rust_use_imports

UNTRUSTED_FS_EXEMPT = {
    "crates/smenos/src/fs_safe.rs",
    "crates/smenos/src/session_dir.rs",
}
FILE_METHODS = {"open", "create", "create_new", "options"}
FS_FUNCS = {
    "read",
    "read_to_string",
    "write",
    "copy",
    "rename",
    "set_permissions",
    "remove_file",
    "remove_dir",
    "remove_dir_all",
    "metadata",
    "symlink_metadata",
}

COMMAND_SPAWN_EXEMPT = {"sandbox.rs", "main.rs", "auth.rs"}

FORBIDDEN_SAFETY_LINTS = {
    "unwrap_used",
    "expect_used",
    "unsafe_code",
    "todo",
    "unimplemented",
    "dbg_macro",
}

COUNT_RULES = ("untrusted_fs", "direct_command_spawn", "allow_attributes")
DEFAULT_FILE_LINES_MAX = 1500


def _code_token_values(text: str) -> list[str]:
    return [
        val
        for kind, val, _, _ in lex_rust(text)
        if kind in ("ident", "punct")
    ]


def _expr_token_values(text: str) -> list[str]:
    return [
        val
        for kind, val, _, _ in lex_rust(text)
        if kind in ("ident", "punct", "number")
    ]


def _count_untrusted_fs(vals: list[str]) -> int:
    imports, use_indices = parse_rust_use_imports(vals)
    fs_mods = {"fs"}
    file_types = {"File"}
    open_options_types = {"OpenOptions"}
    bare_fs_funcs = set()

    for path, local in imports:
        if path in (("std", "fs"), ("fs",)):
            fs_mods.add(local)
        elif path in (("std", "fs", "*"), ("fs", "*")):
            bare_fs_funcs.update(FS_FUNCS)
            file_types.add("File")
            open_options_types.add("OpenOptions")
        elif len(path) >= 2 and path[-2:] == ("fs", "File"):
            file_types.add(local)
        elif path == ("File",):
            file_types.add(local)
        elif len(path) >= 2 and path[-2:] == ("fs", "OpenOptions"):
            open_options_types.add(local)
        elif path == ("OpenOptions",):
            open_options_types.add(local)
        elif len(path) >= 2 and path[-2] == "fs" and path[-1] in FS_FUNCS:
            bare_fs_funcs.add(local)

    count = 0
    n = len(vals)
    for i in range(n):
        if i in use_indices:
            continue
        tok = vals[i]
        if (
            i + 2 < n
            and tok in file_types
            and vals[i + 1] == "::"
            and vals[i + 2] in FILE_METHODS
        ):
            count += 1
            continue
        if tok in open_options_types:
            count += 1
            continue
        if (
            i + 2 < n
            and tok in fs_mods
            and vals[i + 1] == "::"
            and vals[i + 2] in FS_FUNCS
        ):
            count += 1
            continue
        if tok in bare_fs_funcs:
            prev = vals[i - 1] if i > 0 else ""
            nxt = vals[i + 1] if i + 1 < n else ""
            if prev not in (".", "::", "fn") and nxt != ":":
                count += 1
    return count


def _count_command_spawn(vals: list[str]) -> int:
    imports, use_indices = parse_rust_use_imports(vals)
    cmd_types = {"Command"}
    bare_cmd_new = set()

    for path, local in imports:
        if path in (("std", "process", "*"), ("process", "*")):
            cmd_types.add("Command")
        elif len(path) >= 2 and path[-2:] == ("process", "Command"):
            cmd_types.add(local)
        elif path == ("Command",):
            cmd_types.add(local)
        elif len(path) >= 2 and path[-2:] == ("Command", "new"):
            bare_cmd_new.add(local)

    count = 0
    n = len(vals)
    for i in range(n):
        if i in use_indices:
            continue
        tok = vals[i]
        if (
            i + 2 < n
            and tok in cmd_types
            and vals[i + 1] == "::"
            and vals[i + 2] == "new"
        ):
            count += 1
        elif tok in bare_cmd_new:
            prev = vals[i - 1] if i > 0 else ""
            if prev not in (".", "::", "fn"):
                count += 1
    return count


def _scan_attributes(vals: list[str]) -> tuple[int, list[str]]:
    allow_count = 0
    forbidden_lints = []
    n = len(vals)
    i = 0
    while i < n:
        start_bracket = -1
        if vals[i] == "#" and i + 1 < n and vals[i + 1] == "[":
            start_bracket = i + 1
        elif (
            vals[i] == "#"
            and i + 2 < n
            and vals[i + 1] == "!"
            and vals[i + 2] == "["
        ):
            start_bracket = i + 2

        if start_bracket == -1:
            i += 1
            continue

        depth = 1
        j = start_bracket + 1
        while j < n and depth > 0:
            if vals[j] == "[":
                depth += 1
            elif vals[j] == "]":
                depth -= 1
            j += 1

        attr_slice = vals[start_bracket + 1 : max(start_bracket + 1, j - 1)]
        m = len(attr_slice)
        for k in range(m - 1):
            directive = attr_slice[k]
            prev = attr_slice[k - 1] if k > 0 else ""
            if (
                directive in ("allow", "expect", "warn")
                and attr_slice[k + 1] == "("
                and prev != "::"
            ):
                if directive == "allow":
                    allow_count += 1
                p_depth = 1
                p = k + 2
                while p < m and p_depth > 0:
                    if attr_slice[p] == "(":
                        p_depth += 1
                    elif attr_slice[p] == ")":
                        p_depth -= 1
                    elif (
                        p_depth == 1
                        and attr_slice[p] in FORBIDDEN_SAFETY_LINTS
                        and not (p + 1 < m and attr_slice[p + 1] == "=")
                    ):
                        forbidden_lints.append(attr_slice[p])
                    p += 1

        i = j

    return allow_count, forbidden_lints


def _find_matching_open_paren(vals: list[str], close_idx: int) -> int:
    if close_idx < 0 or vals[close_idx] != ")":
        return -1
    depth = 1
    j = close_idx - 1
    while j >= 0:
        if vals[j] == ")":
            depth += 1
        elif vals[j] == "(":
            depth -= 1
            if depth == 0:
                return j
        j -= 1
    return -1


def _has_direct_bounded_chain(vals: list[str], method_idx: int) -> bool:
    method = vals[method_idx]
    if method_idx < 5 or vals[method_idx - 1] != "." or vals[method_idx - 2] != ")":
        return False
    open_idx = _find_matching_open_paren(vals, method_idx - 2)
    if open_idx < 2 or open_idx + 1 >= method_idx - 2:
        return False
    prev_dot = vals[open_idx - 2]
    limiter = vals[open_idx - 1]
    if prev_dot != ".":
        return False
    if limiter == "take":
        return True
    if (
        method == "read_to_string"
        and limiter == "limit"
        and open_idx >= 6
        and vals[open_idx - 6 : open_idx - 2] == [".", "with_config", "(", ")"]
    ):
        return True
    return False


def _count_unbounded_read_to_end(vals: list[str]) -> int:
    _, use_indices = parse_rust_use_imports(vals)
    count = 0
    n = len(vals)
    for i in range(n - 1):
        if i in use_indices:
            continue
        if vals[i] in ("read_to_end", "read_to_string") and vals[i + 1] == "(":
            if i > 0 and vals[i - 1] == "fn":
                continue
            if not _has_direct_bounded_chain(vals, i):
                count += 1
    return count


def collect_boundaries(root: Path) -> dict:
    untrusted_fs = {}
    direct_command_spawn = {}
    smenos_src = root / "crates" / "smenos" / "src"
    if smenos_src.is_dir():
        for path in sorted(smenos_src.glob("**/*.rs")):
            if not path.is_file() or path.is_symlink():
                continue
            rel = path.relative_to(root).as_posix()
            vals = _code_token_values(path.read_text(encoding="utf-8"))
            if rel not in UNTRUSTED_FS_EXEMPT:
                fs_cnt = _count_untrusted_fs(vals)
                if fs_cnt > 0:
                    untrusted_fs[rel] = fs_cnt
            if not (
                path.parent == smenos_src and path.name in COMMAND_SPAWN_EXEMPT
            ):
                cmd_cnt = _count_command_spawn(vals)
                if cmd_cnt > 0:
                    direct_command_spawn[rel] = cmd_cnt

    allow_attributes = {}
    forbidden_suppressions = {}
    unbounded_read_to_end = {}
    crates_dir = root / "crates"
    if crates_dir.is_dir():
        for path in sorted(crates_dir.glob("*/src/**/*.rs")):
            if not path.is_file() or path.is_symlink():
                continue
            rel = path.relative_to(root).as_posix()
            raw_text = path.read_text(encoding="utf-8")
            vals = _code_token_values(raw_text)
            allow_cnt, bad_lints = _scan_attributes(vals)
            if allow_cnt > 0:
                allow_attributes[rel] = allow_cnt
            if bad_lints:
                forbidden_suppressions[rel] = bad_lints
            unbounded_cnt = _count_unbounded_read_to_end(_expr_token_values(raw_text))
            if unbounded_cnt > 0:
                unbounded_read_to_end[rel] = unbounded_cnt

    file_lines = {}
    if crates_dir.is_dir():
        for path in sorted(crates_dir.glob("**/*.rs")):
            if path.is_file() and not path.is_symlink():
                rel = path.relative_to(root).as_posix()
                file_lines[rel] = len(
                    path.read_text(encoding="utf-8").splitlines()
                )

    return {
        "untrusted_fs": untrusted_fs,
        "direct_command_spawn": direct_command_spawn,
        "allow_attributes": allow_attributes,
        "forbidden_suppressions": forbidden_suppressions,
        "unbounded_read_to_end": unbounded_read_to_end,
        "file_lines": file_lines,
    }


def check_boundaries(
    root: Path, baseline_path: Path, write: bool = False
) -> list[str]:
    if not baseline_path.is_file():
        return [f"missing baseline file {baseline_path}"]
    baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
    current = collect_boundaries(root)
    errors = []

    for rel, lints in sorted(current["forbidden_suppressions"].items()):
        joined = ", ".join(sorted(set(lints)))
        errors.append(
            f"forbidden_lint_suppression: {rel} suppresses workspace-denied safety lint(s): {joined}"
        )

    for rel, count in sorted(current["unbounded_read_to_end"].items()):
        errors.append(
            f"unbounded_read_to_end: {rel} has {count} .read_to_end() call(s) without preceding .take()"
        )

    for rule in COUNT_RULES:
        base_map = baseline.get(rule, {})
        cur_map = current[rule]
        base_total = sum(base_map.values())
        cur_total = sum(cur_map.values())
        for rel, count in sorted(cur_map.items()):
            limit = base_map.get(rel, 0)
            if count > limit:
                errors.append(
                    f"{rule}: {rel} has {count} occurrence(s), exceeding baseline {limit}"
                )
        if cur_total > base_total:
            errors.append(
                f"{rule}: total count {cur_total} exceeds baseline total {base_total}"
            )

    max_lines = int(baseline.get("file_lines_max", DEFAULT_FILE_LINES_MAX))
    ceilings = baseline.get("file_lines_ceiling", {})
    for rel, lines in sorted(current["file_lines"].items()):
        limit = int(ceilings.get(rel, max_lines))
        if lines > limit:
            errors.append(
                f"file_lines_max: {rel} has {lines} lines, exceeding ceiling {limit}"
            )

    if write and not errors:
        new_ceilings = {
            rel: lines
            for rel, lines in sorted(current["file_lines"].items())
            if lines > max_lines
        }
        updated = {
            "untrusted_fs": dict(sorted(current["untrusted_fs"].items())),
            "direct_command_spawn": dict(
                sorted(current["direct_command_spawn"].items())
            ),
            "allow_attributes": dict(sorted(current["allow_attributes"].items())),
            "file_lines_max": max_lines,
            "file_lines_ceiling": new_ceilings,
        }
        baseline_path.parent.mkdir(parents=True, exist_ok=True)
        baseline_path.write_text(
            json.dumps(updated, indent=2) + "\n", encoding="utf-8"
        )

    return errors


def _default_root() -> Path:
    proc = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"],
        check=True,
        capture_output=True,
        text=True,
    )
    return Path(proc.stdout.strip())


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="check_boundaries.py")
    parser.add_argument("--root", type=Path, default=None)
    parser.add_argument("--baseline", type=Path, default=None)
    parser.add_argument("--write", action="store_true")
    args = parser.parse_args(argv)
    root = args.root.resolve() if args.root is not None else _default_root()
    baseline = (
        args.baseline.resolve()
        if args.baseline is not None
        else root / "scripts" / "baselines" / "boundaries.json"
    )
    errors = check_boundaries(root, baseline, write=args.write)
    if errors:
        for err in errors:
            print(f"boundaries: {err}", file=sys.stderr)
        return 1
    print("boundaries: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
