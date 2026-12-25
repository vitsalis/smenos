#!/usr/bin/env python3
import argparse
import json
from pathlib import Path
import re
import subprocess
import sys

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from check_policy import lex_rust, parse_rust_use_imports

SHELL_SLEEP_RE = re.compile(r"\bsleep\s+(?:[0-9.]|\$|[\"'-])")
MINUTES_RE = re.compile(
    r'"minutes"\s*(?::|,\s*(?:json!\s*\()?|\s*\]\s*=\s*(?:json!\s*\()?)\s*'
    r"([0-9]+(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?)"
)
RULES = ("thread_sleep", "shell_sleep", "sub_3s_minutes")
CFG_TEST_SEQ = ("#", "[", "cfg", "(", "test", ")", "]")


def extract_cfg_test_tokens_and_text(
    text: str,
) -> tuple[list[tuple[str, str]], list[str], str]:
    tokens = [tok for tok in lex_rust(text) if tok[0] != "comment"]
    all_code_vals = [val for kind, val, _, _ in tokens if kind in ("ident", "punct")]
    lines = text.splitlines(keepends=True)
    line_offsets = [0]
    for ln in lines:
        line_offsets.append(line_offsets[-1] + len(ln))

    def tok_start(tok) -> int:
        return line_offsets[tok[2] - 1] + (tok[3] - 1)

    def tok_end(tok) -> int:
        return tok_start(tok) + len(tok[1])

    selected_tokens = []
    selected_chunks = []
    n = len(tokens)
    i = 0
    while i < n:
        if (
            i + len(CFG_TEST_SEQ) <= n
            and tuple(tok[1] for tok in tokens[i : i + len(CFG_TEST_SEQ)])
            == CFG_TEST_SEQ
        ):
            span_start = tok_start(tokens[i])
            j = i + len(CFG_TEST_SEQ)
            while j < n and tokens[j][1] == "#":
                j += 1
                if j < n and tokens[j][1] == "[":
                    bracket_depth = 1
                    j += 1
                    while j < n and bracket_depth > 0:
                        if tokens[j][1] == "[":
                            bracket_depth += 1
                        elif tokens[j][1] == "]":
                            bracket_depth -= 1
                        j += 1
            brace_depth = 0
            opened = False
            while j < n:
                val = tokens[j][1]
                kind = tokens[j][0]
                if kind == "punct":
                    if val == "{":
                        brace_depth += 1
                        opened = True
                    elif val == "}":
                        brace_depth -= 1
                        if opened and brace_depth == 0:
                            j += 1
                            break
                    elif val == ";" and not opened:
                        j += 1
                        break
                j += 1
            span_end = tok_end(tokens[j - 1]) if j > i else len(text)
            selected_tokens.extend((t[0], t[1]) for t in tokens[i:j])
            selected_chunks.append(text[span_start:span_end])
            i = j
        else:
            i += 1
    return selected_tokens, all_code_vals, "\n".join(selected_chunks)


def _scan_tokens_and_text(
    tokens: list[tuple[str, str]],
    raw_text: str,
    outer_code_vals: list[str] | None = None,
) -> tuple[int, int, int]:
    code_vals = [val for kind, val in tokens if kind in ("ident", "punct")]
    imports, use_indices = parse_rust_use_imports(code_vals)
    if outer_code_vals is not None:
        outer_imports, _ = parse_rust_use_imports(outer_code_vals)
        imports = outer_imports + imports

    thread_mods = {"thread"}
    bare_sleeps = set()
    for path, local in imports:
        if path in (("std", "thread"), ("thread",)):
            thread_mods.add(local)
        elif path in (("std", "thread", "*"), ("thread", "*")):
            bare_sleeps.add("sleep")
        elif len(path) >= 2 and path[-2:] == ("thread", "sleep"):
            bare_sleeps.add(local)

    thread_sleeps = 0
    n = len(code_vals)
    for idx in range(n):
        if idx in use_indices:
            continue
        tok = code_vals[idx]
        if (
            idx + 2 < n
            and tok in thread_mods
            and code_vals[idx + 1] == "::"
            and code_vals[idx + 2] == "sleep"
        ):
            thread_sleeps += 1
        elif tok in bare_sleeps:
            prev = code_vals[idx - 1] if idx > 0 else ""
            nxt = code_vals[idx + 1] if idx + 1 < n else ""
            if prev not in (".", "::", "fn") and nxt != ":":
                thread_sleeps += 1

    shell_sleeps = 0
    for kind, val in tokens:
        if kind == "string":
            shell_sleeps += len(SHELL_SLEEP_RE.findall(val))

    sub_3s = 0
    for match in MINUTES_RE.finditer(raw_text):
        try:
            minutes = float(match.group(1))
        except ValueError:
            continue
        if 0.0 < minutes < 0.05:
            sub_3s += 1

    return thread_sleeps, shell_sleeps, sub_3s


def collect_test_sleeps(root: Path) -> dict[str, dict[str, int]]:
    thread_map = {}
    shell_map = {}
    minutes_map = {}
    crates_dir = root / "crates"
    if not crates_dir.is_dir():
        return {
            "thread_sleep": thread_map,
            "shell_sleep": shell_map,
            "sub_3s_minutes": minutes_map,
        }

    for path in sorted(crates_dir.glob("*/tests/**/*.rs")):
        if not path.is_file() or path.is_symlink():
            continue
        rel = path.relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8")
        tokens = [(k, v) for k, v, _, _ in lex_rust(text) if k != "comment"]
        ts, ss, m3 = _scan_tokens_and_text(tokens, text)
        if ts > 0:
            thread_map[rel] = ts
        if ss > 0:
            shell_map[rel] = ss
        if m3 > 0:
            minutes_map[rel] = m3

    for path in sorted(crates_dir.glob("*/src/**/*.rs")):
        if not path.is_file() or path.is_symlink():
            continue
        rel = path.relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8")
        tokens, outer_vals, span_text = extract_cfg_test_tokens_and_text(text)
        if not tokens:
            continue
        ts, ss, m3 = _scan_tokens_and_text(tokens, span_text, outer_vals)
        if ts > 0:
            thread_map[rel] = ts
        if ss > 0:
            shell_map[rel] = ss
        if m3 > 0:
            minutes_map[rel] = m3

    return {
        "thread_sleep": thread_map,
        "shell_sleep": shell_map,
        "sub_3s_minutes": minutes_map,
    }


def check_test_sleeps(
    root: Path, baseline_path: Path, write: bool = False
) -> list[str]:
    if not baseline_path.is_file():
        return [f"missing baseline file {baseline_path}"]
    baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
    current = collect_test_sleeps(root)
    errors = []

    for rule in RULES:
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

    if write and not errors:
        updated = {
            rule: dict(sorted(current[rule].items()))
            for rule in RULES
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
    parser = argparse.ArgumentParser(prog="check_test_sleeps.py")
    parser.add_argument("--root", type=Path, default=None)
    parser.add_argument("--baseline", type=Path, default=None)
    parser.add_argument("--write", action="store_true")
    args = parser.parse_args(argv)
    root = args.root.resolve() if args.root is not None else _default_root()
    baseline = (
        args.baseline.resolve()
        if args.baseline is not None
        else root / "scripts" / "baselines" / "test_sleeps.json"
    )
    errors = check_test_sleeps(root, baseline, write=args.write)
    if errors:
        for err in errors:
            print(f"test-sleeps: {err}", file=sys.stderr)
        return 1
    print("test-sleeps: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
