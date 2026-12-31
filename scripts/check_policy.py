#!/usr/bin/env python3
from __future__ import annotations

import argparse
import ast
import io
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tokenize

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import toml_compat as tomllib

DOC_CANDIDATE_RE = re.compile(r"(^|/)(README|CHANGELOG)[^/]*$|(^|/)docs/|\.md$")
DOC_ALLOWED_RE = re.compile(
    r"^README\.md$"
    r"|^SECURITY\.md$"
    r"|^docs/[a-z0-9_-]+\.md$"
    r"|^crates/agent/prompt\.md$"
    r"|^\.agents/skills/[^/]+/SKILL\.md$"
    r"|(^|/)(AGENTS|CLAUDE)\.md$"
)
EXACT_PIN_RE = re.compile(
    r"^=[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$"
)
LEGACY_ENV_RE = re.compile(rb"SWARM_|AGENT_SESSION")
LEGACY_EXEMPT_PREFIXES = (
    "scripts/check_policy.py",
    "scripts/tests/",
)
SHELL_COMMENT_BOUNDARY_CHARS = (" ", "\t", ";", "&", "|", "(", ")", "`")
SHELL_WORD_STOP_CHARS = set(" \t\r\n;&|<>()")
YAML_BLOCK_HEADER_RE = re.compile(
    r"^(?:[+-]([1-9])?|([1-9])[+-]?)?(?:[ \t]+(#.*))?[ \t]*$"
)


def _advance_pos(chunk: str, line: int, line_start: int, chunk_start: int):
    nl_count = chunk.count("\n")
    if nl_count == 0:
        return line, line_start
    last_nl = chunk.rfind("\n")
    return line + nl_count, chunk_start + last_nl + 1


def lex_rust(text: str):
    tokens = []
    n = len(text)
    i = 0
    line = 1
    line_start = 0

    while i < n:
        ch = text[i]
        if ch in " \t\r\n":
            j = i + 1
            while j < n and text[j] in " \t\r\n":
                j += 1
            line, line_start = _advance_pos(text[i:j], line, line_start, i)
            i = j
            continue

        col = i - line_start + 1

        if text.startswith("//", i):
            nl = text.find("\n", i + 2)
            end = n if nl == -1 else nl
            tokens.append(("comment", text[i:end], line, col))
            i = end
            continue

        if text.startswith("/*", i):
            start = i
            start_line = line
            start_col = col
            i += 2
            depth = 1
            while i < n and depth > 0:
                next_open = text.find("/*", i)
                next_close = text.find("*/", i)
                if next_close == -1:
                    line, line_start = _advance_pos(
                        text[i:n], line, line_start, i
                    )
                    i = n
                    break
                if next_open != -1 and next_open < next_close:
                    line, line_start = _advance_pos(
                        text[i : next_open + 2], line, line_start, i
                    )
                    i = next_open + 2
                    depth += 1
                else:
                    line, line_start = _advance_pos(
                        text[i : next_close + 2], line, line_start, i
                    )
                    i = next_close + 2
                    depth -= 1
            tokens.append(("comment", text[start:i], start_line, start_col))
            continue

        p_end = -1
        if text.startswith(("br", "cr"), i):
            p_end = i + 2
        elif ch == "r":
            p_end = i + 1
        if p_end != -1:
            j = p_end
            while j < n and text[j] == "#":
                j += 1
            if j < n and text[j] == '"':
                hashes = j - p_end
                closing = '"' + ("#" * hashes)
                close_idx = text.find(closing, j + 1)
                end = n if close_idx == -1 else close_idx + len(closing)
                chunk = text[i:end]
                tokens.append(("string", chunk, line, col))
                line, line_start = _advance_pos(chunk, line, line_start, i)
                i = end
                continue

        if ch == '"' or text.startswith(('b"', 'c"'), i):
            start = i
            start_line = line
            start_col = col
            i += 1 if ch == '"' else 2
            while i < n:
                if text[i] == "\\":
                    step = 2 if i + 1 < n else 1
                    line, line_start = _advance_pos(
                        text[i : i + step], line, line_start, i
                    )
                    i += step
                elif text[i] == '"':
                    i += 1
                    break
                else:
                    if text[i] == "\n":
                        line += 1
                        line_start = i + 1
                    i += 1
            tokens.append(("string", text[start:i], start_line, start_col))
            continue

        if ch == "'" or text.startswith("b'", i):
            q = i + 1 if ch == "'" else i + 2
            if q < n and text[q] == "\\":
                end = q + 2 if q + 1 < n else n
                while end < n and text[end] not in ("'", "\n"):
                    end += 1
                if end < n and text[end] == "'":
                    end += 1
                    tokens.append(("char", text[i:end], line, col))
                    i = end
                    continue
            if (
                q + 1 < n
                and text[q] not in ("'", "\\", "\n")
                and text[q + 1] == "'"
            ):
                end = q + 2
                tokens.append(("char", text[i:end], line, col))
                i = end
                continue
            if ch == "'":
                j = i + 1
                while j < n and (text[j].isalnum() or text[j] == "_"):
                    j += 1
                tokens.append(("lifetime", text[i:j], line, col))
                i = j
                continue

        if (
            text.startswith("r#", i)
            and i + 2 < n
            and (text[i + 2].isalpha() or text[i + 2] == "_")
        ):
            j = i + 3
            while j < n and (text[j].isalnum() or text[j] == "_"):
                j += 1
            tokens.append(("ident", text[i:j], line, col))
            i = j
            continue

        if ch.isalpha() or ch == "_":
            j = i + 1
            while j < n and (text[j].isalnum() or text[j] == "_"):
                j += 1
            tokens.append(("ident", text[i:j], line, col))
            i = j
            continue

        if ch.isdigit():
            j = i + 1
            if ch == "0" and j < n and text[j] in ("x", "X", "o", "O", "b", "B"):
                j += 1
                while j < n and (text[j].isalnum() or text[j] == "_"):
                    j += 1
            else:
                while j < n and (text[j].isdigit() or text[j] == "_"):
                    j += 1
                trailing_dot = False
                if j < n and text[j] == ".":
                    if j + 1 < n and text[j + 1].isdigit():
                        j += 1
                        while j < n and (text[j].isdigit() or text[j] == "_"):
                            j += 1
                    elif j + 1 == n or not (
                        text[j + 1] == "."
                        or text[j + 1].isalpha()
                        or text[j + 1] == "_"
                    ):
                        j += 1
                        trailing_dot = True
                if not trailing_dot:
                    if j < n and text[j] in ("e", "E"):
                        k = j + 1
                        if k < n and text[k] in ("+", "-"):
                            k += 1
                        if k < n and (text[k].isdigit() or text[k] == "_"):
                            j = k + 1
                            while j < n and (
                                text[j].isdigit() or text[j] == "_"
                            ):
                                j += 1
                    if j < n and (text[j].isalpha() or text[j] == "_"):
                        j += 1
                        while j < n and (text[j].isalnum() or text[j] == "_"):
                            j += 1
            tokens.append(("number", text[i:j], line, col))
            i = j
            continue

        if text.startswith("::", i):
            tokens.append(("punct", "::", line, col))
            i += 2
            continue

        tokens.append(("punct", ch, line, col))
        i += 1

    return tokens


def _is_rust_ident(val: str) -> bool:
    return bool(val) and (val[0].isalpha() or val[0] == "_")


def parse_rust_use_imports(
    code_vals: list[str],
) -> tuple[list[tuple[tuple[str, ...], str]], set[int]]:
    imports = []
    excluded_indices = set()
    n = len(code_vals)

    def parse_tree(pos: int, end: int, prefix: tuple[str, ...]) -> int:
        cur = prefix
        if pos < end and code_vals[pos] == "::":
            pos += 1
        while pos < end:
            tok = code_vals[pos]
            if tok == "*":
                imports.append((cur + ("*",), "*"))
                return pos + 1
            if tok == "{":
                pos += 1
                while pos < end and code_vals[pos] != "}":
                    next_pos = parse_tree(pos, end, cur)
                    if next_pos <= pos:
                        pos += 1
                    else:
                        pos = next_pos
                    if pos < end and code_vals[pos] == ",":
                        pos += 1
                if pos < end and code_vals[pos] == "}":
                    pos += 1
                return pos
            if not _is_rust_ident(tok):
                return pos + 1
            if pos + 1 < end and code_vals[pos + 1] == "::":
                cur = cur + (tok,)
                pos += 2
                continue
            full_path = cur if tok == "self" else cur + (tok,)
            default_local = cur[-1] if (tok == "self" and cur) else tok
            if (
                pos + 2 < end
                and code_vals[pos + 1] == "as"
                and _is_rust_ident(code_vals[pos + 2])
            ):
                local_name = code_vals[pos + 2]
                pos += 3
            else:
                local_name = default_local
                pos += 1
            if local_name != "_":
                imports.append((full_path, local_name))
            return pos
        return pos

    i = 0
    while i < n:
        if (
            code_vals[i] == "use"
            and i + 1 < n
            and (
                code_vals[i + 1] in ("::", "*", "{")
                or _is_rust_ident(code_vals[i + 1])
            )
        ):
            brace_depth = 0
            j = i + 1
            while j < n:
                if code_vals[j] == "{":
                    brace_depth += 1
                elif code_vals[j] == "}":
                    brace_depth = max(0, brace_depth - 1)
                elif code_vals[j] == ";" and brace_depth == 0:
                    break
                j += 1
            end = min(j, n)
            for idx in range(i, min(end + 1, n)):
                excluded_indices.add(idx)
            parse_tree(i + 1, end, ())
            i = end + 1
            continue

        if (
            code_vals[i] == "type"
            and i + 3 < n
            and _is_rust_ident(code_vals[i + 1])
            and code_vals[i + 2] == "="
        ):
            alias_name = code_vals[i + 1]
            j = i + 3
            path_parts = []
            if j < n and code_vals[j] == "::":
                j += 1
            while j < n and _is_rust_ident(code_vals[j]):
                path_parts.append(code_vals[j])
                if j + 1 < n and code_vals[j + 1] == "::":
                    j += 2
                else:
                    j += 1
                    break
            semi = j
            while semi < n and code_vals[semi] != ";":
                semi += 1
            if path_parts:
                imports.append((tuple(path_parts), alias_name))
                for idx in range(i, min(semi + 1, n)):
                    excluded_indices.add(idx)
            i = semi + 1
            continue

        i += 1

    return imports, excluded_indices


def scan_rust_comments(text: str):
    return [
        (line, col, value)
        for kind, value, line, col in lex_rust(text)
        if kind == "comment"
    ]


def _has_docstring(node) -> int | None:
    if not getattr(node, "body", None):
        return None
    first = node.body[0]
    if (
        isinstance(first, ast.Expr)
        and isinstance(first.value, ast.Constant)
        and isinstance(first.value.value, str)
    ):
        return first.lineno
    return None


def scan_python_violations(text: str, filename: str = "<python>") -> list[str]:
    errors = []
    try:
        for tok in tokenize.generate_tokens(io.StringIO(text).readline):
            if tok.type == tokenize.COMMENT:
                line, col = tok.start
                if line == 1 and col == 0 and tok.string.startswith("#!"):
                    continue
                errors.append(
                    f"{filename}:{line}:{col + 1}: Python comments are not allowed"
                )
    except (tokenize.TokenError, IndentationError) as exc:
        errors.append(f"{filename}: tokenize error: {exc}")
        return errors

    try:
        tree = ast.parse(text, filename=filename)
    except SyntaxError as exc:
        errors.append(f"{filename}:{exc.lineno or 1}: syntax error: {exc.msg}")
        return errors

    for node in ast.walk(tree):
        if isinstance(
            node,
            (ast.Module, ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef),
        ):
            lineno = _has_docstring(node)
            if lineno is not None:
                errors.append(
                    f"{filename}:{lineno}: Python docstrings are not allowed"
                )
    return errors


def _parse_heredoc_op(text: str, pos: int) -> tuple[str, bool, int] | None:
    n = len(text)
    j = pos + 2
    strip_tabs = False
    if j < n and text[j] == "-":
        strip_tabs = True
        j += 1
    while j < n and text[j] in (" ", "\t"):
        j += 1
    if j >= n or text[j] in SHELL_WORD_STOP_CHARS:
        return None
    delim_chars = []
    while j < n and text[j] not in SHELL_WORD_STOP_CHARS:
        ch = text[j]
        if ch == "'":
            j += 1
            while j < n and text[j] not in ("'", "\n"):
                delim_chars.append(text[j])
                j += 1
            if j < n and text[j] == "'":
                j += 1
        elif ch == '"':
            j += 1
            while j < n and text[j] not in ('"', "\n"):
                if text[j] == "\\" and j + 1 < n and text[j + 1] in ('"', "\\", "$", "`"):
                    j += 1
                delim_chars.append(text[j])
                j += 1
            if j < n and text[j] == '"':
                j += 1
        elif ch == "\\" and j + 1 < n and text[j + 1] != "\n":
            delim_chars.append(text[j + 1])
            j += 2
        else:
            delim_chars.append(ch)
            j += 1
    delim = "".join(delim_chars)
    if not delim:
        return None
    return delim, strip_tabs, j


def _consume_heredocs(
    text: str, pos: int, line: int, pending: list[tuple[str, bool]]
) -> tuple[int, int]:
    n = len(text)
    i = pos
    cur_line = line
    for delim, strip_tabs in pending:
        while i < n:
            nl = text.find("\n", i)
            end = n if nl == -1 else nl
            raw_line = text[i:end].rstrip("\r")
            check_line = raw_line.lstrip("\t") if strip_tabs else raw_line
            if nl == -1:
                i = n
            else:
                i = nl + 1
                cur_line += 1
            if check_line == delim:
                break
    return i, cur_line


def _step_char(text: str, pos: int, line: int, col: int) -> tuple[int, int, int]:
    if text[pos] == "\n":
        return pos + 1, line + 1, 1
    return pos + 1, line, col + 1


def _scan_double_quoted(
    text: str, pos: int, line: int, col: int
) -> tuple[int, int, int]:
    n = len(text)
    pos += 1
    col += 1
    while pos < n:
        if text[pos] == "\\":
            pos, line, col = _step_char(text, pos, line, col)
            if pos < n:
                pos, line, col = _step_char(text, pos, line, col)
        elif text[pos] == '"':
            return pos + 1, line, col + 1
        else:
            pos, line, col = _step_char(text, pos, line, col)
    return pos, line, col


def _skip_comment_line(text: str, pos: int, line: int) -> tuple[int, int, int]:
    nl = text.find("\n", pos)
    if nl == -1:
        return len(text), line, 1
    return nl + 1, line + 1, 1


def scan_shell_comments(text: str) -> list[tuple[int, int]]:
    hits = []
    n = len(text)
    i = 0
    line = 1
    col = 1

    if text.startswith("#!"):
        nl = text.find("\n")
        if nl == -1:
            return []
        i = nl + 1
        line = 2
        col = 1

    stack = []
    pending_heredocs = []

    while i < n:
        ch = text[i]
        ctx = stack[-1] if stack else None

        if ctx == "sq":
            if ch == "'":
                stack.pop()
            i, line, col = _step_char(text, i, line, col)
            continue

        if ch == "\\":
            i, line, col = _step_char(text, i, line, col)
            if i < n:
                i, line, col = _step_char(text, i, line, col)
            continue

        if ctx == "ansi_sq":
            if ch == "'":
                stack.pop()
            i, line, col = _step_char(text, i, line, col)
            continue

        if ctx == "dq":
            if text.startswith("$((", i):
                stack.extend(("arith", "arith"))
                col += 3
                i += 3
                continue
            if text.startswith("$(", i):
                stack.append("cmdsub")
                col += 2
                i += 2
                continue
            if text.startswith("${", i):
                stack.append("brace")
                col += 2
                i += 2
                continue
            if ch == '"':
                stack.pop()
            i, line, col = _step_char(text, i, line, col)
            continue

        if ctx == "arith":
            if text.startswith("$((", i):
                stack.extend(("arith", "arith"))
                col += 3
                i += 3
                continue
            if text.startswith("$(", i):
                stack.append("cmdsub")
                col += 2
                i += 2
                continue
            if ch == "(":
                stack.append("arith")
            elif ch == ")":
                stack.pop()
            i, line, col = _step_char(text, i, line, col)
            continue

        if text.startswith("$'", i):
            stack.append("ansi_sq")
            col += 2
            i += 2
            continue

        if ch == "'":
            stack.append("sq")
            col += 1
            i += 1
            continue

        if ch == '"':
            stack.append("dq")
            col += 1
            i += 1
            continue

        if text.startswith("$((", i):
            stack.extend(("arith", "arith"))
            col += 3
            i += 3
            continue

        if text.startswith("$(", i):
            stack.append("cmdsub")
            col += 2
            i += 2
            continue

        if text.startswith("${", i):
            stack.append("brace")
            col += 2
            i += 2
            continue

        if ctx == "brace":
            if ch == "{":
                stack.append("brace")
            elif ch == "}":
                stack.pop()
            i, line, col = _step_char(text, i, line, col)
            continue

        if text.startswith("((", i):
            stack.extend(("arith", "arith"))
            col += 2
            i += 2
            continue

        if ch == "(" and ctx in ("cmdsub", "paren"):
            stack.append("paren")
            col += 1
            i += 1
            continue

        if ch == ")" and ctx in ("cmdsub", "paren"):
            stack.pop()
            col += 1
            i += 1
            continue

        if text.startswith("<<<", i):
            col += 3
            i += 3
            continue

        if text.startswith("<<", i):
            parsed = _parse_heredoc_op(text, i)
            if parsed is not None:
                delim, strip_tabs, next_i = parsed
                pending_heredocs.append((delim, strip_tabs))
                col += next_i - i
                i = next_i
                continue

        if ch == "#":
            prev_ch = text[i - 1] if col > 1 and i > 0 else ""
            if col == 1 or prev_ch in SHELL_COMMENT_BOUNDARY_CHARS:
                hits.append((line, col))
                nl = text.find("\n", i)
                if nl == -1:
                    break
                i = nl
                continue

        if ch == "\n":
            i += 1
            line += 1
            col = 1
            if pending_heredocs:
                i, line = _consume_heredocs(text, i, line, pending_heredocs)
                pending_heredocs = []
            continue

        col += 1
        i += 1

    return hits


def _find_matching_quote_on_line(
    chars: list[tuple[str, int, int]], start: int, quote: str
) -> int | None:
    j = start + 1
    m = len(chars)
    while j < m:
        ch = chars[j][0]
        if quote == '"' and ch == "\\" and j + 1 < m:
            j += 2
            continue
        if ch == quote:
            return j
        j += 1
    return None


def _find_matching_brace_on_line(
    chars: list[tuple[str, int, int]], start: int
) -> int | None:
    depth = 1
    j = start + 2
    m = len(chars)
    while j < m:
        ch = chars[j][0]
        if ch == "\\" and j + 1 < m:
            j += 2
            continue
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return j
        j += 1
    return None


def scan_makefile_comments(text: str) -> list[tuple[int, int]]:
    hits = []
    logical_lines = []
    current = []
    n = len(text)
    i = 0
    line = 1
    col = 1

    while i < n:
        ch = text[i]
        if ch == "\\" and i + 1 < n and text[i + 1] == "\n":
            i += 2
            line += 1
            col = 1
            continue
        if ch == "\n":
            logical_lines.append(current)
            current = []
            i += 1
            line += 1
            col = 1
            continue
        current.append((ch, line, col))
        i += 1
        col += 1
    if current:
        logical_lines.append(current)

    for chars in logical_lines:
        if not chars:
            continue
        is_recipe = chars[0][0] == "\t"
        m = len(chars)
        j = 0
        cmd_start = 0
        if is_recipe:
            j = 1
            while j < m and chars[j][0] in (" ", "\t", "@", "-", "+"):
                j += 1
            cmd_start = j
        while j < m:
            ch, ln, cl = chars[j]
            if ch == "\\" and j + 1 < m:
                j += 2
                continue
            if is_recipe:
                if ch == "$" and j + 1 < m and chars[j + 1][0] == "{":
                    close_brace = _find_matching_brace_on_line(chars, j)
                    if close_brace is not None:
                        j = close_brace + 1
                        continue
                if ch in ("'", '"'):
                    close_q = _find_matching_quote_on_line(chars, j, ch)
                    if close_q is not None:
                        j = close_q + 1
                        continue
            if ch == "#":
                if not is_recipe:
                    hits.append((ln, cl))
                    break
                if (
                    j == cmd_start
                    or chars[j - 1][0] in SHELL_COMMENT_BOUNDARY_CHARS
                ):
                    hits.append((ln, cl))
                    break
            j += 1

    return hits


def _scan_toml_multiline(
    text: str, pos: int, line: int, col: int, quote: str
) -> tuple[int, int, int]:
    n = len(text)
    delim = quote * 3
    allow_escape = quote == '"'
    pos += 3
    col += 3
    while pos < n:
        if allow_escape and text[pos] == "\\":
            pos, line, col = _step_char(text, pos, line, col)
            if pos < n:
                pos, line, col = _step_char(text, pos, line, col)
        elif text.startswith(delim, pos):
            q = 0
            while pos + q < n and text[pos + q] == quote:
                q += 1
            consume = min(q, 5)
            return pos + consume, line, col + consume
        else:
            pos, line, col = _step_char(text, pos, line, col)
    return pos, line, col


def scan_toml_comments(text: str) -> list[tuple[int, int]]:
    hits = []
    n = len(text)
    i = 0
    line = 1
    col = 1

    while i < n:
        if text.startswith('"""', i):
            i, line, col = _scan_toml_multiline(text, i, line, col, '"')
            continue

        if text.startswith("'''", i):
            i, line, col = _scan_toml_multiline(text, i, line, col, "'")
            continue

        if text[i] == '"':
            i, line, col = _scan_double_quoted(text, i, line, col)
            continue

        if text[i] == "'":
            i += 1
            col += 1
            while i < n:
                if text[i] == "'":
                    i += 1
                    col += 1
                    break
                i, line, col = _step_char(text, i, line, col)
            continue

        if text[i] == "#":
            hits.append((line, col))
            i, line, col = _skip_comment_line(text, i, line)
            continue

        i, line, col = _step_char(text, i, line, col)

    return hits


def scan_yaml_comments(text: str) -> list[tuple[int, int]]:
    hits = []
    n = len(text)
    i = 0
    line = 1
    col = 1
    flow_depth = 0
    at_value_start = True
    line_had_token = False
    node_indent = -1

    while i < n:
        ch = text[i]
        prev_ch = text[i - 1] if col > 1 and i > 0 else ""

        if ch in (" ", "\t", "\r"):
            i, line, col = _step_char(text, i, line, col)
            continue

        if ch == "\n":
            i, line, col = _step_char(text, i, line, col)
            if flow_depth == 0:
                at_value_start = True
                line_had_token = False
                node_indent = -1
            continue

        if ch == "#" and (col == 1 or prev_ch in (" ", "\t")):
            hits.append((line, col))
            i, line, col = _skip_comment_line(text, i, line)
            if flow_depth == 0:
                at_value_start = True
                line_had_token = False
                node_indent = -1
            continue

        if at_value_start and flow_depth == 0 and ch in ("|", ">"):
            nl = text.find("\n", i)
            eol = n if nl == -1 else nl
            rest = text[i + 1 : eol].rstrip("\r")
            header = YAML_BLOCK_HEADER_RE.match(rest)
            if header is not None:
                if header.group(3) is not None:
                    hits.append((line, col + 1 + rest.index("#")))
                if nl == -1:
                    break
                parent_indent = node_indent if node_indent >= 0 else col - 2
                explicit = header.group(1) or header.group(2)
                content_indent = (
                    (parent_indent if parent_indent >= 0 else 0) + int(explicit)
                    if explicit is not None
                    else None
                )
                i = nl + 1
                line += 1
                col = 1
                while i < n:
                    next_nl = text.find("\n", i)
                    line_end = n if next_nl == -1 else next_nl
                    raw_line = text[i:line_end].rstrip("\r")
                    indent = len(raw_line) - len(raw_line.lstrip(" "))
                    if indent < len(raw_line):
                        if content_indent is None:
                            if indent <= parent_indent:
                                break
                            content_indent = indent
                        elif indent < content_indent:
                            break
                    if next_nl == -1:
                        i = n
                    else:
                        i = next_nl + 1
                        line += 1
                        col = 1
                at_value_start = True
                line_had_token = False
                node_indent = -1
                continue

        if (
            at_value_start
            and flow_depth == 0
            and ch in ("-", "?")
            and (i + 1 == n or text[i + 1] in (" ", "\t", "\r", "\n"))
        ):
            if node_indent == -1:
                node_indent = col - 1
            i, line, col = _step_char(text, i, line, col)
            continue

        if flow_depth == 0 and not line_had_token:
            node_indent = col - 1
            line_had_token = True

        if at_value_start and ch == '"':
            i, line, col = _scan_double_quoted(text, i, line, col)
            at_value_start = False
            continue

        if at_value_start and ch == "'":
            i += 1
            col += 1
            while i < n:
                if text.startswith("''", i):
                    i += 2
                    col += 2
                elif text[i] == "'":
                    i += 1
                    col += 1
                    break
                else:
                    i, line, col = _step_char(text, i, line, col)
            at_value_start = False
            continue

        if at_value_start and ch in ("&", "!"):
            while i < n and text[i] not in (" ", "\t", "\r", "\n", ",", "]", "}"):
                i, line, col = _step_char(text, i, line, col)
            continue

        if ch in ("[", "{") and (at_value_start or flow_depth > 0):
            flow_depth += 1
            at_value_start = True
            i, line, col = _step_char(text, i, line, col)
            continue

        if ch in ("]", "}") and flow_depth > 0:
            flow_depth -= 1
            at_value_start = False
            i, line, col = _step_char(text, i, line, col)
            continue

        if ch == "," and flow_depth > 0:
            at_value_start = True
            i, line, col = _step_char(text, i, line, col)
            continue

        if ch == ":" and (
            flow_depth > 0
            or i + 1 == n
            or text[i + 1] in (" ", "\t", "\r", "\n")
        ):
            at_value_start = True
            i, line, col = _step_char(text, i, line, col)
            continue

        at_value_start = False
        i, line, col = _step_char(text, i, line, col)

    return hits


def list_repo_files(root: Path) -> list[str]:
    proc = subprocess.run(
        [
            "git",
            "-C",
            str(root),
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
        check=True,
        capture_output=True,
    )
    entries = [
        raw.decode("utf-8")
        for raw in proc.stdout.split(b"\0")
        if raw
    ]
    result = []
    seen = set()
    for rel in entries:
        if rel in seen:
            continue
        full = root / rel
        if os.path.isfile(full) and not os.path.islink(full):
            seen.add(rel)
            result.append(rel)
    result.sort()
    return result


def check_doc_paths(rel_paths: list[str]) -> list[str]:
    errors = []
    for rel in rel_paths:
        if DOC_CANDIDATE_RE.search(rel) and not DOC_ALLOWED_RE.search(rel):
            errors.append(
                f"{rel}: documentation files are allowed only as README.md, SECURITY.md, "
                "docs/[a-z0-9_-]+.md, crates/agent/prompt.md, AGENTS.md, CLAUDE.md, and "
                ".agents/skills/*/SKILL.md"
            )
    return errors


def _validate_workspace_dep(rel: str, name: str, spec) -> list[str]:
    if isinstance(spec, str):
        if not EXACT_PIN_RE.match(spec):
            return [
                f"{rel}: workspace dependency {name!r} has version {spec!r}; "
                'pin external dependencies with exact "=x.y.z"'
            ]
        return []
    if isinstance(spec, dict):
        if "path" in spec:
            return []
        if "git" in spec:
            return [
                f"{rel}: workspace dependency {name!r} uses git source; "
                'pin crates.io dependencies with exact "=x.y.z"'
            ]
        version = spec.get("version")
        if not isinstance(version, str) or not EXACT_PIN_RE.match(version):
            return [
                f"{rel}: workspace dependency {name!r} has version {version!r}; "
                'pin external dependencies with exact "=x.y.z"'
            ]
        return []
    return [f"{rel}: workspace dependency {name!r} has unsupported specification"]


def _validate_member_dep_table(rel: str, section: str, deps: dict) -> list[str]:
    errors = []
    for name, spec in sorted(deps.items()):
        if isinstance(spec, dict) and (
            (spec.get("workspace") is True and "version" not in spec)
            or isinstance(spec.get("path"), str)
        ):
            continue
        errors.append(
            f"{rel}: [{section}] dependency {name!r} must use "
            "`workspace = true` or `path = ...`"
        )
    return errors


def _check_forbidden_cargo_tables(rel: str, data: dict) -> list[str]:
    errors = []
    for forbidden in ("patch", "replace"):
        if forbidden in data:
            errors.append(
                f"{rel}: [{forbidden}] overrides are not allowed in Cargo.toml"
            )
    return errors


def check_cargo_pins(
    root: Path,
    rel_paths: list[str],
    parsed_tomls: dict[str, dict] | None = None,
    invalid_tomls: set[str] | None = None,
) -> list[str]:
    errors = []
    parsed = parsed_tomls or {}
    invalid = invalid_tomls or set()
    root_toml = root / "Cargo.toml"
    member_set = {
        rel
        for rel in rel_paths
        if rel != "Cargo.toml" and rel.endswith("/Cargo.toml")
    }

    if root_toml.is_file() and "Cargo.toml" not in invalid:
        data = parsed.get("Cargo.toml")
        if data is None:
            try:
                data = tomllib.loads(root_toml.read_text(encoding="utf-8"))
            except tomllib.TOMLDecodeError as exc:
                errors.append(f"Cargo.toml: invalid TOML: {exc}")
                data = None
        if data is not None:
            errors.extend(_check_forbidden_cargo_tables("Cargo.toml", data))
            ws_deps = data.get("workspace", {}).get("dependencies", {})
            for name, spec in sorted(ws_deps.items()):
                errors.extend(_validate_workspace_dep("Cargo.toml", name, spec))
            for sec in ("dependencies", "dev-dependencies", "build-dependencies"):
                for name, spec in sorted(data.get(sec, {}).items()):
                    errors.extend(
                        _validate_workspace_dep("Cargo.toml", name, spec)
                    )
            for target_name, target_cfg in sorted(
                data.get("target", {}).items()
            ):
                if isinstance(target_cfg, dict):
                    for sec in (
                        "dependencies",
                        "dev-dependencies",
                        "build-dependencies",
                    ):
                        for name, spec in sorted(
                            target_cfg.get(sec, {}).items()
                        ):
                            errors.extend(
                                _validate_workspace_dep(
                                    f"Cargo.toml [target.{target_name}.{sec}]",
                                    name,
                                    spec,
                                )
                            )
            for member in data.get("workspace", {}).get("members", []):
                candidate = f"{member}/Cargo.toml"
                candidate_path = root / candidate
                if candidate_path.is_file() and not candidate_path.is_symlink():
                    member_set.add(candidate)

    for rel in sorted(member_set):
        if rel in invalid:
            continue
        data = parsed.get(rel)
        if data is None:
            try:
                data = tomllib.loads((root / rel).read_text(encoding="utf-8"))
            except tomllib.TOMLDecodeError as exc:
                errors.append(f"{rel}: invalid TOML: {exc}")
                continue
        errors.extend(_check_forbidden_cargo_tables(rel, data))
        for sec in ("dependencies", "dev-dependencies", "build-dependencies"):
            if sec in data:
                errors.extend(_validate_member_dep_table(rel, sec, data[sec]))
        for target_name, target_cfg in sorted(data.get("target", {}).items()):
            if isinstance(target_cfg, dict):
                for sec in (
                    "dependencies",
                    "dev-dependencies",
                    "build-dependencies",
                ):
                    if sec in target_cfg:
                        errors.extend(
                            _validate_member_dep_table(
                                rel, f"target.{target_name}.{sec}", target_cfg[sec]
                            )
                        )
    return errors


def check_legacy_env(root: Path, rel_paths: list[str]) -> list[str]:
    errors = []
    for rel in rel_paths:
        if any(
            rel == p or (p.endswith("/") and rel.startswith(p))
            for p in LEGACY_EXEMPT_PREFIXES
        ):
            continue
        raw = (root / rel).read_bytes()
        if not LEGACY_ENV_RE.search(raw):
            continue
        for lineno, line_bytes in enumerate(raw.splitlines(), 1):
            if LEGACY_ENV_RE.search(line_bytes):
                errors.append(
                    f"{rel}:{lineno}: legacy SWARM_* and AGENT_SESSION "
                    "environment variable names are not allowed"
                )
    return errors


def check_shell_syntax(root: Path, shell_files: list[str]) -> list[str]:
    errors = []
    shellcheck = shutil.which("shellcheck")
    for rel in shell_files:
        full = root / rel
        bash_res = subprocess.run(
            ["bash", "-n", str(full)],
            capture_output=True,
            text=True,
        )
        if bash_res.returncode != 0:
            detail = (bash_res.stderr or bash_res.stdout).strip()
            errors.append(f"{rel}: bash -n failed: {detail}")
        if shellcheck is not None:
            sc_res = subprocess.run(
                [shellcheck, "-x", str(full)],
                cwd=root,
                capture_output=True,
                text=True,
            )
            if sc_res.returncode != 0:
                detail = (sc_res.stdout or sc_res.stderr).strip()
                errors.append(f"{rel}: shellcheck failed:\n{detail}")
    return errors


def check_repo(root: Path) -> list[str]:
    rel_paths = list_repo_files(root)
    errors = []
    shell_files = []
    parsed_tomls = {}
    invalid_tomls = set()

    for rel in rel_paths:
        full = root / rel
        name = Path(rel).name
        if rel.endswith(".rs"):
            text = full.read_text(encoding="utf-8")
            for line, col, _ in scan_rust_comments(text):
                errors.append(
                    f"{rel}:{line}:{col}: comments are not allowed in Rust source"
                )
        elif rel.endswith(".py"):
            text = full.read_text(encoding="utf-8")
            errors.extend(scan_python_violations(text, rel))
        elif rel.endswith(".sh"):
            shell_files.append(rel)
            text = full.read_text(encoding="utf-8")
            for line, col in scan_shell_comments(text):
                errors.append(
                    f"{rel}:{line}:{col}: comments are not allowed in shell scripts"
                )
        elif name == "Makefile" or rel.endswith(".mk"):
            text = full.read_text(encoding="utf-8")
            for line, col in scan_makefile_comments(text):
                errors.append(
                    f"{rel}:{line}:{col}: comments are not allowed in Makefiles"
                )
        elif rel.endswith(".toml"):
            text = full.read_text(encoding="utf-8")
            for line, col in scan_toml_comments(text):
                errors.append(
                    f"{rel}:{line}:{col}: comments are not allowed in TOML configuration"
                )
            try:
                parsed_tomls[rel] = tomllib.loads(text)
            except tomllib.TOMLDecodeError as exc:
                invalid_tomls.add(rel)
                errors.append(f"{rel}: invalid TOML: {exc}")
        elif rel.endswith((".yml", ".yaml")):
            text = full.read_text(encoding="utf-8")
            for line, col in scan_yaml_comments(text):
                errors.append(
                    f"{rel}:{line}:{col}: comments are not allowed in YAML configuration"
                )

    errors.extend(check_shell_syntax(root, shell_files))
    errors.extend(check_doc_paths(rel_paths))
    errors.extend(check_legacy_env(root, rel_paths))
    errors.extend(
        check_cargo_pins(
            root,
            rel_paths,
            parsed_tomls=parsed_tomls,
            invalid_tomls=invalid_tomls,
        )
    )
    return errors


def default_root() -> Path:
    proc = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"],
        check=True,
        capture_output=True,
        text=True,
    )
    return Path(proc.stdout.strip())


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="check_policy.py")
    parser.add_argument("--root", type=Path, default=None)
    args = parser.parse_args(argv)
    root = args.root.resolve() if args.root is not None else default_root()
    errors = check_repo(root)
    if errors:
        for err in errors:
            print(f"policy: {err}", file=sys.stderr)
        return 1
    print("policy: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
