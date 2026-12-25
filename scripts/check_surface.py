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

from check_policy import lex_rust, list_repo_files

CONST_STR_RE = re.compile(
    r'(?:pub\s+)?const\s+([A-Z0-9_]+)\s*:\s*&str\s*=\s*"([^"]+)"\s*;'
)
COMMAND_ARM_RE = re.compile(r"if\s+command\s*==\s*([A-Z0-9_]+)")
ENV_LITERAL_RE = re.compile(r"\b(SMENOS_[A-Z0-9_]*)\b")
EVENT_EMIT_RE = re.compile(
    r'"event"\s*:\s*(?:"([a-z0-9_]+)"|(EVENT_[A-Z0-9_]+))'
    r'|event\["event"\]\s*=\s*json!\(\s*(?:"([a-z0-9_]+)"|(EVENT_[A-Z0-9_]+))\s*\)'
)
LINK_DEF_RE = re.compile(r"^\[[^\]]+\]:\s+\S+")
FENCE_RE = re.compile(r"^(```+|~~~+)\s*([A-Za-z0-9_-]*)\s*$")
PLACEHOLDER_RE = re.compile(r"<[A-Za-z0-9_.-]+>")
MAX_PROSE_COLUMNS = 80
EXPECTED_EVENT_COUNT = 21
TEST_HOOK_ALLOWED_FILES = {
    "crates/smenos/src/config.rs",
    "crates/smenos/src/supervise.rs",
}


def check_cli_subcommands(root: Path) -> list[str]:
    errors = []
    main_rs = (root / "crates" / "smenos" / "src" / "main.rs").read_text(
        encoding="utf-8"
    )
    config_rs = (root / "crates" / "smenos" / "src" / "config.rs").read_text(
        encoding="utf-8"
    )
    config_md = (root / "docs" / "configuration.md").read_text(encoding="utf-8")

    consts = dict(CONST_STR_RE.findall(config_rs))
    consts.update(dict(CONST_STR_RE.findall(main_rs)))

    usage_match = re.search(
        r'const\s+USAGE\s*:\s*&str\s*=\s*"((?:\\.|[^"\\])*)"\s*;',
        main_rs,
        re.S,
    )
    if not usage_match:
        return ["crates/smenos/src/main.rs: could not locate USAGE constant"]
    usage_text = usage_match.group(1).replace("\\n", "\n")

    subcommands = set()
    for name, val in CONST_STR_RE.findall(main_rs):
        if name.endswith("_COMMAND") and val != "supervise":
            subcommands.add(val)
    for const_name in COMMAND_ARM_RE.findall(main_rs):
        val = consts.get(const_name)
        if val and val != "supervise":
            subcommands.add(val)

    for cmd in sorted(subcommands):
        needle = f"smenos {cmd}"
        if needle not in usage_text:
            errors.append(
                f"crates/smenos/src/main.rs: subcommand {cmd!r} missing from USAGE"
            )
        if needle not in config_md:
            errors.append(
                f"docs/configuration.md: subcommand `{needle}` is not documented"
            )

    for global_flag in ("--help | -h", "--version | -V"):
        if global_flag not in usage_text:
            errors.append(
                f"crates/smenos/src/main.rs: `{global_flag}` missing from USAGE"
            )
        if global_flag not in config_md:
            errors.append(
                f"docs/configuration.md: `{global_flag}` is not documented"
            )

    return errors


def check_env_vars(root: Path) -> list[str]:
    errors = []
    doc_texts = []
    docs_dir = root / "docs"
    if docs_dir.is_dir():
        for doc_path in sorted(docs_dir.glob("*.md")):
            doc_texts.append(doc_path.read_text(encoding="utf-8"))
    prompt_path = root / "crates" / "agent" / "prompt.md"
    if prompt_path.is_file():
        doc_texts.append(prompt_path.read_text(encoding="utf-8"))
    combined_docs = "\n".join(doc_texts)

    test_const_names = set()
    config_rs_path = root / "crates" / "smenos" / "src" / "config.rs"
    if config_rs_path.is_file():
        for cname, cval in CONST_STR_RE.findall(
            config_rs_path.read_text(encoding="utf-8")
        ):
            if cval.startswith("SMENOS_TEST_"):
                test_const_names.add(cname)

    found_vars = set()
    for path in sorted((root / "crates").glob("*/src/**/*.rs")):
        rel = path.relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8")
        for tok_kind, tok_val, line, _ in lex_rust(text):
            if tok_kind == "ident" and tok_val in test_const_names:
                if rel not in TEST_HOOK_ALLOWED_FILES:
                    errors.append(
                        f"{rel}:{line}: test-hook constant {tok_val} is only allowed in "
                        "config.rs and supervise.rs"
                    )
            if tok_kind == "string":
                for var in ENV_LITERAL_RE.findall(tok_val):
                    if var == "SMENOS_":
                        continue
                    if var.startswith("SMENOS_TEST_"):
                        if rel not in TEST_HOOK_ALLOWED_FILES:
                            errors.append(
                                f"{rel}:{line}: {var} is only allowed in config.rs and supervise.rs"
                            )
                    else:
                        found_vars.add(var)

    for var in sorted(found_vars):
        if var not in combined_docs:
            errors.append(
                f"environment variable {var!r} in crates/ is not documented in docs/ or crates/agent/prompt.md"
            )
    return errors


def check_journal_events(root: Path) -> list[str]:
    errors = []
    sup_path = root / "crates" / "smenos" / "src" / "supervise.rs"
    sup_text = sup_path.read_text(encoding="utf-8")
    consts = {
        name: val
        for name, val in CONST_STR_RE.findall(sup_text)
        if name.startswith("EVENT_")
    }
    emitted = set(consts.values())
    for lit1, c1, lit2, c2 in EVENT_EMIT_RE.findall(sup_text):
        for lit in (lit1, lit2):
            if lit:
                emitted.add(lit)
        for cname in (c1, c2):
            if cname and cname in consts:
                emitted.add(consts[cname])

    if len(emitted) < EXPECTED_EVENT_COUNT:
        errors.append(
            f"crates/smenos/src/supervise.rs: expected at least {EXPECTED_EVENT_COUNT} "
            f"journal events, found {len(emitted)}"
        )

    config_md = (root / "docs" / "configuration.md").read_text(encoding="utf-8")
    for ev in sorted(emitted):
        if f"`{ev}`" not in config_md:
            errors.append(
                f"docs/configuration.md: supervisor journal event `{ev}` is not documented"
            )
    return errors


def _extract_struct_fields(config_rs: str, struct_name: str) -> set[str]:
    pattern = re.compile(
        rf"(?:pub\s+)?struct\s+{re.escape(struct_name)}\s*\{{([^}}]*)\}}",
        re.S,
    )
    match = pattern.search(config_rs)
    if not match:
        raise ValueError(f"missing struct {struct_name} in config.rs")
    fields = set()
    for line in match.group(1).splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#["):
            continue
        field_match = re.match(r"(?:pub\s+)?([a-z0-9_]+)\s*:", stripped)
        if field_match:
            fields.add(field_match.group(1))
    return fields


def _extract_objective_fields(config_rs: str) -> dict[str, set[str]]:
    match = re.search(
        r"enum\s+RawObjective\s*\{(.*?)\n\}",
        config_rs,
        re.S,
    )
    if not match:
        raise ValueError("missing enum RawObjective in config.rs")
    body = match.group(1)
    variants = {}
    for v_name, v_body in re.findall(r"([A-Za-z0-9]+)\s*\{([^}]*)\}", body, re.S):
        kebab = re.sub(r"(?<!^)(?=[A-Z])", "-", v_name).lower()
        fields = {"kind"}
        for line in v_body.splitlines():
            stripped = line.strip()
            if not stripped or stripped.startswith("#["):
                continue
            fm = re.match(r"([a-z0-9_]+)\s*:", stripped)
            if fm:
                fields.add(fm.group(1))
        variants[kebab] = fields
    return variants


def _strip_jsonc_comments(raw: str) -> str:
    out = []
    n = len(raw)
    i = 0
    while i < n:
        ch = raw[i]
        if ch == '"':
            out.append(ch)
            i += 1
            while i < n:
                out.append(raw[i])
                if raw[i] == "\\" and i + 1 < n:
                    i += 1
                    out.append(raw[i])
                elif raw[i] == '"':
                    i += 1
                    break
                i += 1
            continue
        if raw.startswith("//", i):
            nl = raw.find("\n", i + 2)
            if nl == -1:
                break
            i = nl
            continue
        out.append(ch)
        i += 1
    cleaned = "".join(out)
    cleaned = PLACEHOLDER_RE.sub('"placeholder"', cleaned)
    return cleaned


def _extract_fenced_json_blocks(text: str) -> list[tuple[int, str, str]]:
    blocks = []
    lines = text.splitlines()
    in_fence = False
    fence_marker = ""
    fence_lang = ""
    fence_start = 0
    buf = []
    for lineno, line in enumerate(lines, 1):
        stripped = line.strip()
        if not in_fence:
            m = FENCE_RE.match(stripped)
            if m:
                in_fence = True
                fence_marker = m.group(1)[0] * len(m.group(1))
                fence_lang = m.group(2)
                fence_start = lineno
                buf = []
        else:
            if stripped.startswith(fence_marker) and stripped.strip(fence_marker[0]) == "":
                if fence_lang in ("json", "jsonc"):
                    blocks.append((fence_start, fence_lang, "\n".join(buf)))
                in_fence = False
            else:
                buf.append(line)
    return blocks


def _validate_keys(
    rel: str, lineno: int, label: str, obj: dict, allowed: set[str]
) -> list[str]:
    unknown = sorted(set(obj.keys()) - allowed)
    return [
        f"{rel}:{lineno}: unknown key {k!r} in {label} JSON example"
        for k in unknown
    ]


def check_doc_json_blocks(root: Path) -> list[str]:
    errors = []
    config_rs = (root / "crates" / "smenos" / "src" / "config.rs").read_text(
        encoding="utf-8"
    )
    schemas = {
        "config": _extract_struct_fields(config_rs, "RawConfig"),
        "agent_spec": _extract_struct_fields(config_rs, "RawAgentSpec"),
        "prices": _extract_struct_fields(config_rs, "Prices"),
        "judge_proxy": _extract_struct_fields(config_rs, "RawJudgeProxy"),
        "relay": _extract_struct_fields(config_rs, "Relay"),
        "judge": _extract_struct_fields(config_rs, "RawJudge"),
        "preflight": _extract_struct_fields(config_rs, "RawPreflight"),
        "recheck": _extract_struct_fields(config_rs, "RawRecheck"),
        "objectives": _extract_objective_fields(config_rs),
    }

    targets = []
    readme = root / "README.md"
    if readme.is_file():
        targets.append(readme)
    docs_dir = root / "docs"
    if docs_dir.is_dir():
        targets.extend(sorted(docs_dir.glob("*.md")))
    skills_dir = root / ".agents" / "skills"
    if skills_dir.is_dir():
        targets.extend(sorted(skills_dir.glob("*/SKILL.md")))

    def validate_objective_obj(rel: str, lineno: int, obj: dict):
        kind = obj.get("kind")
        if kind not in schemas["objectives"]:
            errors.append(
                f"{rel}:{lineno}: unknown objective kind {kind!r} in JSON example"
            )
            return
        errors.extend(
            _validate_keys(
                rel,
                lineno,
                f"objective({kind})",
                obj,
                schemas["objectives"][kind],
            )
        )

    for path in targets:
        rel = path.relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8")
        for lineno, lang, raw_block in _extract_fenced_json_blocks(text):
            source = (
                _strip_jsonc_comments(raw_block) if lang == "jsonc" else raw_block
            )
            try:
                parsed = json.loads(source)
            except json.JSONDecodeError as exc:
                errors.append(
                    f"{rel}:{lineno}: invalid {lang} block: {exc}"
                )
                continue
            if not isinstance(parsed, dict):
                continue

            if "kind" in parsed and parsed.get("kind") in schemas["objectives"]:
                validate_objective_obj(rel, lineno, parsed)
            elif "command" in parsed and "objective" in parsed:
                errors.extend(
                    _validate_keys(rel, lineno, "judge.json", parsed, schemas["judge"])
                )
                if isinstance(parsed.get("preflight"), dict):
                    errors.extend(
                        _validate_keys(
                            rel,
                            lineno,
                            "judge.json preflight",
                            parsed["preflight"],
                            schemas["preflight"],
                        )
                    )
                if isinstance(parsed.get("recheck"), dict):
                    errors.extend(
                        _validate_keys(
                            rel,
                            lineno,
                            "judge.json recheck",
                            parsed["recheck"],
                            schemas["recheck"],
                        )
                    )
                if isinstance(parsed.get("objective"), dict):
                    validate_objective_obj(rel, lineno, parsed["objective"])
            elif any(
                k in parsed
                for k in ("package", "agents", "budget_dollars", "judge_proxy", "relay")
            ):
                errors.extend(
                    _validate_keys(
                        rel, lineno, "config.json", parsed, schemas["config"]
                    )
                )
                if isinstance(parsed.get("prices"), dict):
                    errors.extend(
                        _validate_keys(
                            rel,
                            lineno,
                            "config.json prices",
                            parsed["prices"],
                            schemas["prices"],
                        )
                    )
                if isinstance(parsed.get("relay"), dict):
                    errors.extend(
                        _validate_keys(
                            rel,
                            lineno,
                            "config.json relay",
                            parsed["relay"],
                            schemas["relay"],
                        )
                    )
                if isinstance(parsed.get("judge_proxy"), dict):
                    for ep_name, ep_val in parsed["judge_proxy"].items():
                        if isinstance(ep_val, dict):
                            errors.extend(
                                _validate_keys(
                                    rel,
                                    lineno,
                                    f"config.json judge_proxy.{ep_name}",
                                    ep_val,
                                    schemas["judge_proxy"],
                                )
                            )
                if isinstance(parsed.get("agents"), list):
                    for idx, spec in enumerate(parsed["agents"]):
                        if isinstance(spec, dict):
                            errors.extend(
                                _validate_keys(
                                    rel,
                                    lineno,
                                    f"config.json agents[{idx}]",
                                    spec,
                                    schemas["agent_spec"],
                                )
                            )
                            if isinstance(spec.get("prices"), dict):
                                errors.extend(
                                    _validate_keys(
                                        rel,
                                        lineno,
                                        f"config.json agents[{idx}].prices",
                                        spec["prices"],
                                        schemas["prices"],
                                    )
                                )
    return errors


def check_markdown_line_lengths(
    root: Path, files: list[str] | None = None
) -> list[str]:
    rel_paths = list_repo_files(root) if files is None else sorted(files)
    errors = []
    for rel in rel_paths:
        if not rel.endswith(".md"):
            continue
        full = root / rel
        if not full.is_file() or full.is_symlink():
            continue
        lines = full.read_text(encoding="utf-8").splitlines()
        in_fence = False
        fence_char = ""
        fence_len = 0
        for lineno, line in enumerate(lines, 1):
            stripped = line.strip()
            if not in_fence:
                m = FENCE_RE.match(stripped)
                if m:
                    in_fence = True
                    fence_char = m.group(1)[0]
                    fence_len = len(m.group(1))
                    continue
            else:
                if (
                    stripped.startswith(fence_char * fence_len)
                    and stripped.strip(fence_char) == ""
                ):
                    in_fence = False
                continue

            if stripped.startswith("|") and stripped.endswith("|"):
                continue
            if stripped.startswith("<"):
                continue
            if LINK_DEF_RE.match(stripped):
                continue
            if len(line) > MAX_PROSE_COLUMNS:
                errors.append(
                    f"{rel}:{lineno}: prose line is {len(line)} characters (max {MAX_PROSE_COLUMNS})"
                )
    return errors


def check_surface(root: Path, files: list[str] | None = None) -> list[str]:
    errors = []
    errors.extend(check_cli_subcommands(root))
    errors.extend(check_env_vars(root))
    errors.extend(check_journal_events(root))
    errors.extend(check_doc_json_blocks(root))
    errors.extend(check_markdown_line_lengths(root, files=files))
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
    parser = argparse.ArgumentParser(prog="check_surface.py")
    parser.add_argument("--root", type=Path, default=None)
    args = parser.parse_args(argv)
    root = args.root.resolve() if args.root is not None else _default_root()
    errors = check_surface(root)
    if errors:
        for err in errors:
            print(f"surface: {err}", file=sys.stderr)
        return 1
    print("surface: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
