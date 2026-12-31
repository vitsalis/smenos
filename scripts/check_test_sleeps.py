#!/usr/bin/env python3
from __future__ import annotations

import json
from pathlib import Path
import re
import sys

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from check_boundaries import check_count_rules, run_ratchet_cli, write_baseline
from check_policy import lex_rust, parse_rust_use_imports

SHELL_SLEEP_RE = re.compile(r"\bsleep\s+(?:[0-9.]|\$|[\"'-])")
MINUTES_RE = re.compile(
    r'"minutes"\s*(?::|,\s*(?:json!\s*\()?|\s*\]\s*=\s*(?:json!\s*\()?)\s*'
    r"([0-9]+(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?)"
)
RULES = ("thread_sleep", "shell_sleep", "sub_3s_minutes")
CFG_TEST_SEQ = ("#", "[", "cfg", "(", "test", ")", "]")
ITEM_KEYWORDS = {
    "fn",
    "mod",
    "struct",
    "enum",
    "union",
    "trait",
    "impl",
    "use",
    "const",
    "static",
    "type",
    "extern",
    "async",
    "unsafe",
    "default",
    "auto",
    "macro_rules",
}
WEAK_ITEM_KEYWORDS = {"union", "default", "auto", "macro_rules"}


def extract_cfg_test_tokens_and_text(
    text: str,
) -> tuple[list[tuple[str, str]], list[str], str]:
    tokens = [tok for tok in lex_rust(text) if tok[0] != "comment"]
    all_code_vals = [val for kind, val, _, _ in tokens if kind in ("ident", "punct")]
    line_offsets = [0]
    pos = text.find("\n")
    while pos != -1:
        line_offsets.append(pos + 1)
        pos = text.find("\n", pos + 1)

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

            k = j
            if k < n and tokens[k][:2] == ("ident", "pub"):
                k += 1
                if k < n and tokens[k][:2] == ("punct", "("):
                    vis_depth = 1
                    k += 1
                    while k < n and vis_depth > 0:
                        if tokens[k][:2] == ("punct", "("):
                            vis_depth += 1
                        elif tokens[k][:2] == ("punct", ")"):
                            vis_depth -= 1
                        k += 1
            first_kw = tokens[k][1] if k < n and tokens[k][0] == "ident" else ""
            is_item = first_kw in ITEM_KEYWORDS and not (
                first_kw in WEAK_ITEM_KEYWORDS
                and k + 1 < n
                and tokens[k + 1][:2] == ("punct", ":")
            )
            semi_only = first_kw in ("use", "static", "type", "let") or (
                first_kw == "const"
                and k + 2 < n
                and tokens[k + 1][0] == "ident"
                and tokens[k + 2][:2] == ("punct", ":")
            )

            brace_depth = 0
            paren_depth = 0
            bracket_depth = 0
            opened = False
            while j < n:
                kind = tokens[j][0]
                val = tokens[j][1]
                if kind == "punct":
                    if val == "{":
                        brace_depth += 1
                        opened = True
                    elif val == "}":
                        if brace_depth == 0:
                            if paren_depth == 0 and bracket_depth == 0:
                                break
                        else:
                            brace_depth -= 1
                            if (
                                opened
                                and not semi_only
                                and brace_depth == 0
                                and paren_depth == 0
                                and bracket_depth == 0
                            ):
                                j += 1
                                if j < n and tokens[j][:2] == ("punct", ";"):
                                    j += 1
                                break
                    elif val == "(":
                        paren_depth += 1
                    elif val == ")":
                        if paren_depth == 0:
                            if brace_depth == 0 and bracket_depth == 0:
                                break
                        else:
                            paren_depth -= 1
                    elif val == "[":
                        bracket_depth += 1
                    elif val == "]":
                        if bracket_depth == 0:
                            if brace_depth == 0 and paren_depth == 0:
                                break
                        else:
                            bracket_depth -= 1
                    elif (
                        val == ";"
                        and brace_depth == 0
                        and paren_depth == 0
                        and bracket_depth == 0
                        and (not opened or semi_only)
                    ):
                        j += 1
                        break
                    elif (
                        val == ","
                        and not is_item
                        and not opened
                        and brace_depth == 0
                        and paren_depth == 0
                        and bracket_depth == 0
                    ):
                        j += 1
                        break
                j += 1
            span_end = tok_end(tokens[j - 1])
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
        minutes = float(match.group(1))
        if 0.0 < minutes < 0.05:
            sub_3s += 1

    return thread_sleeps, shell_sleeps, sub_3s


def collect_test_sleeps(root: Path) -> dict[str, dict[str, int]]:
    thread_map = {}
    shell_map = {}
    minutes_map = {}
    crates_dir = root / "crates"

    for pattern, cfg_test_only in (
        ("*/tests/**/*.rs", False),
        ("*/src/**/*.rs", True),
    ):
        for path in sorted(crates_dir.glob(pattern)):
            if not path.is_file() or path.is_symlink():
                continue
            rel = path.relative_to(root).as_posix()
            text = path.read_text(encoding="utf-8")
            if cfg_test_only:
                tokens, outer_vals, span_text = extract_cfg_test_tokens_and_text(
                    text
                )
                if not tokens:
                    continue
                ts, ss, m3 = _scan_tokens_and_text(tokens, span_text, outer_vals)
            else:
                tokens = [(k, v) for k, v, _, _ in lex_rust(text) if k != "comment"]
                ts, ss, m3 = _scan_tokens_and_text(tokens, text)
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
    errors = check_count_rules(baseline, current, RULES)

    if write and not errors:
        updated = {
            rule: dict(sorted(current[rule].items()))
            for rule in RULES
        }
        write_baseline(baseline_path, updated)

    return errors


def main(argv: list[str] | None = None) -> int:
    return run_ratchet_cli(
        "check_test_sleeps.py",
        "test-sleeps",
        "test_sleeps.json",
        check_test_sleeps,
        argv,
    )


if __name__ == "__main__":
    raise SystemExit(main())
