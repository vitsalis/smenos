#!/usr/bin/env python3
import argparse
import json
from pathlib import Path
import re
import sys

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from check_policy import default_root, lex_rust, list_repo_files

CONST_STR_RE = re.compile(
    r'(?:pub\s+)?const\s+([A-Z0-9_]+)\s*:\s*&str\s*=\s*"([^"]+)"\s*;'
)
MACRO_STR_RE = re.compile(
    r'macro_rules!\s+([a-z0-9_]+)\s*\{\s*\(\)\s*=>\s*\{\s*"((?:\\.|[^"\\])*)"\s*\}\s*;?\s*\}',
    re.S,
)
CONCAT_USAGE_RE = re.compile(
    r'(?:pub\s+)?const\s+USAGE\s*:\s*&str\s*=\s*concat!\((.*?)\)\s*;',
    re.S,
)
CONCAT_PART_RE = re.compile(r'"((?:\\.|[^"\\])*)"|([a-z0-9_]+)\!\(\)')
COMMAND_ARM_RE = re.compile(r"\bcommand\s*==\s*([A-Z0-9_]+)")
ENV_LITERAL_RE = re.compile(r"\b(SMENOS_[A-Z0-9_]*)\b")
LINK_DEF_RE = re.compile(r"^\[[^\]]+\]:\s+\S+")
FENCE_RE = re.compile(r"^(```+|~~~+)\s*([A-Za-z0-9_-]*)\s*$")
MAX_PROSE_COLUMNS = 80
EXPECTED_EVENT_COUNT = 21
TEST_HOOK_ALLOWED_FILES = {
    "crates/smenos/src/config.rs",
    "crates/smenos/src/supervise.rs",
}


def _extract_usage_text(source: str) -> str | None:
    concat_match = CONCAT_USAGE_RE.search(source)
    if not concat_match:
        return None
    macros = {
        name: val.replace("\\n", "\n")
        for name, val in MACRO_STR_RE.findall(source)
    }
    pieces = []
    for str_lit, macro_name in CONCAT_PART_RE.findall(concat_match.group(1)):
        if macro_name:
            if macro_name not in macros:
                return None
            pieces.append(macros[macro_name])
        else:
            pieces.append(str_lit.replace("\\n", "\n"))
    return "".join(pieces)


def check_cli_subcommands(root: Path) -> list[str]:
    errors = []
    main_rs = (root / "crates" / "smenos" / "src" / "main.rs").read_text(
        encoding="utf-8"
    )
    cli_rs = (root / "crates" / "smenos" / "src" / "cli.rs").read_text(
        encoding="utf-8"
    )
    config_rs = (root / "crates" / "smenos" / "src" / "config.rs").read_text(
        encoding="utf-8"
    )
    config_md = (root / "docs" / "configuration.md").read_text(encoding="utf-8")

    consts = dict(CONST_STR_RE.findall(config_rs))
    consts.update(dict(CONST_STR_RE.findall(cli_rs)))
    consts.update(dict(CONST_STR_RE.findall(main_rs)))

    usage_text = _extract_usage_text(cli_rs)
    if usage_text is None:
        return ["crates/smenos/src/cli.rs: could not locate USAGE constant"]

    subcommands = set()
    for name, val in CONST_STR_RE.findall(cli_rs) + CONST_STR_RE.findall(main_rs):
        if name.endswith("_COMMAND") and val != "supervise":
            subcommands.add(val)
    for const_name in COMMAND_ARM_RE.findall(main_rs):
        val = consts.get(const_name)
        if val and val != "supervise":
            subcommands.add(val)

    for cmd in sorted(subcommands):
        needle = f"smenos {cmd}"
        pattern = re.compile(rf"\b{re.escape(needle)}(?![A-Za-z0-9_-])")
        if not pattern.search(usage_text):
            errors.append(
                f"crates/smenos/src/cli.rs: subcommand {cmd!r} missing from USAGE"
            )
        if not pattern.search(config_md):
            errors.append(
                f"docs/configuration.md: subcommand `{needle}` is not documented"
            )

    for global_flag in ("--help | -h", "--version | -V"):
        if global_flag not in usage_text:
            errors.append(
                f"crates/smenos/src/cli.rs: `{global_flag}` missing from USAGE"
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


def _extract_serde_rename(attr_tokens: list[tuple[str, str]]) -> str | None:
    if (
        len(attr_tokens) < 4
        or attr_tokens[0] != ("ident", "serde")
        or attr_tokens[1] != ("punct", "(")
        or attr_tokens[-1] != ("punct", ")")
    ):
        return None
    inner = attr_tokens[2:-1]
    depth = 0
    i = 0
    while i < len(inner):
        kind, val = inner[i]
        if kind == "punct" and val in ("(", "[", "{"):
            depth += 1
        elif kind == "punct" and val in (")", "]", "}"):
            depth -= 1
        elif (
            depth == 0
            and kind == "ident"
            and val == "rename"
            and i + 2 < len(inner)
            and inner[i + 1] == ("punct", "=")
            and inner[i + 2][0] == "string"
        ):
            raw = inner[i + 2][1]
            if raw.startswith('"') and raw.endswith('"'):
                return json.loads(raw)
        i += 1
    return None


def _extract_run_event_variants(events_rs: str) -> list[str] | None:
    tokens = [
        (kind, val)
        for kind, val, _, _ in lex_rust(events_rs)
        if kind != "comment"
    ]
    n = len(tokens)
    body_start = None
    for idx in range(n - 2):
        if (
            tokens[idx] == ("ident", "enum")
            and tokens[idx + 1] == ("ident", "RunEvent")
            and tokens[idx + 2] == ("punct", "{")
        ):
            body_start = idx + 3
            break
    if body_start is None:
        return None

    variants = []
    brace_depth = 1
    paren_depth = 0
    bracket_depth = 0
    at_variant_start = True
    pending_rename = None
    i = body_start
    while i < n and brace_depth > 0:
        kind, val = tokens[i]
        if (
            brace_depth == 1
            and paren_depth == 0
            and bracket_depth == 0
            and at_variant_start
        ):
            if (
                kind == "punct"
                and val == "#"
                and i + 1 < n
                and tokens[i + 1] == ("punct", "[")
            ):
                attr_depth = 1
                j = i + 2
                attr_tokens = []
                while j < n and attr_depth > 0:
                    ak, av = tokens[j]
                    if ak == "punct" and av == "[":
                        attr_depth += 1
                        attr_tokens.append((ak, av))
                    elif ak == "punct" and av == "]":
                        attr_depth -= 1
                        if attr_depth > 0:
                            attr_tokens.append((ak, av))
                    else:
                        attr_tokens.append((ak, av))
                    j += 1
                rename_val = _extract_serde_rename(attr_tokens)
                if rename_val is not None:
                    pending_rename = rename_val
                i = j
                continue
            if kind == "ident":
                raw_ident = val[2:] if val.startswith("r#") else val
                ev_name = (
                    pending_rename
                    if pending_rename is not None
                    else re.sub(r"(?<!^)(?=[A-Z])", "_", raw_ident).lower()
                )
                variants.append(ev_name)
                at_variant_start = False
                pending_rename = None
                i += 1
                continue

        if kind == "punct":
            if val == "{":
                brace_depth += 1
            elif val == "}":
                brace_depth -= 1
                if brace_depth == 0:
                    break
            elif val == "(":
                paren_depth += 1
            elif val == ")":
                paren_depth -= 1
            elif val == "[":
                bracket_depth += 1
            elif val == "]":
                bracket_depth -= 1
            elif (
                val == ","
                and brace_depth == 1
                and paren_depth == 0
                and bracket_depth == 0
            ):
                at_variant_start = True
                pending_rename = None
        i += 1

    return variants


def check_journal_events(root: Path) -> list[str]:
    errors = []
    events_path = root / "crates" / "smenos" / "src" / "events.rs"
    source_rel = events_path.relative_to(root).as_posix()
    if not events_path.is_file():
        return [f"{source_rel}: missing journal events module"]
    events_text = events_path.read_text(encoding="utf-8")
    variants = _extract_run_event_variants(events_text)
    if variants is None:
        return [f"{source_rel}: could not locate pub enum RunEvent"]
    variant_events = set(variants)
    const_events = {
        val
        for name, val in CONST_STR_RE.findall(events_text)
        if name.startswith("EVENT_")
    }

    if len(variant_events) < EXPECTED_EVENT_COUNT:
        errors.append(
            f"{source_rel}: expected at least {EXPECTED_EVENT_COUNT} "
            f"RunEvent variants, found {len(variant_events)}"
        )

    for ev in sorted(variant_events - const_events):
        errors.append(
            f"{source_rel}: RunEvent variant `{ev}` has no matching EVENT_* constant"
        )
    for ev in sorted(const_events - variant_events):
        errors.append(
            f"{source_rel}: EVENT_* constant `{ev}` has no matching RunEvent variant"
        )

    config_md = (root / "docs" / "configuration.md").read_text(encoding="utf-8")
    for ev in sorted(variant_events | const_events):
        if f"`{ev}`" not in config_md:
            errors.append(
                f"docs/configuration.md: supervisor journal event `{ev}` is not documented"
            )
    return errors


def _extract_struct_fields(
    source: str, struct_name: str, source_name: str
) -> set[str]:
    pattern = re.compile(
        rf"(?:pub(?:\s*\([^)]*\))?\s+)?struct\s+{re.escape(struct_name)}\s*\{{([^}}]*)\}}",
        re.S,
    )
    match = pattern.search(source)
    if not match:
        raise ValueError(f"missing struct {struct_name} in {source_name}")
    fields = set()
    for line in match.group(1).splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#["):
            continue
        field_match = re.match(
            r"(?:pub(?:\s*\([^)]*\))?\s+)?([a-z0-9_]+)\s*:", stripped
        )
        if field_match:
            fields.add(field_match.group(1))
    return fields


def _extract_objective_fields(manifest_rs: str) -> dict[str, set[str]]:
    match = re.search(
        r"enum\s+RawObjective\s*\{(.*?)\n\}",
        manifest_rs,
        re.S,
    )
    if not match:
        raise ValueError("missing enum RawObjective in config/manifest.rs")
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
    return "".join(out)


def _split_markdown_fences(
    text: str,
) -> tuple[list[tuple[int, str]], list[tuple[int, str, str]]]:
    prose = []
    blocks = []
    in_fence = False
    fence_marker = ""
    fence_lang = ""
    fence_start = 0
    buf = []
    for lineno, line in enumerate(text.splitlines(), 1):
        stripped = line.strip()
        if not in_fence:
            m = FENCE_RE.match(stripped)
            if m:
                in_fence = True
                fence_marker = m.group(1)
                fence_lang = m.group(2)
                fence_start = lineno
                buf = []
            else:
                prose.append((lineno, line))
        else:
            if (
                stripped.startswith(fence_marker)
                and stripped.strip(fence_marker[0]) == ""
            ):
                blocks.append((fence_start, fence_lang, "\n".join(buf)))
                in_fence = False
            else:
                buf.append(line)
    return prose, blocks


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
    manifest_rs = (
        root / "crates" / "smenos" / "src" / "config" / "manifest.rs"
    ).read_text(encoding="utf-8")
    schemas = {
        "config": _extract_struct_fields(config_rs, "RawConfig", "config.rs"),
        "agent_spec": _extract_struct_fields(
            config_rs, "RawAgentSpec", "config.rs"
        ),
        "prices": _extract_struct_fields(config_rs, "Prices", "config.rs"),
        "model_spec": _extract_struct_fields(
            config_rs, "RawModelSpecObj", "config.rs"
        ),
        "manifest": _extract_struct_fields(
            manifest_rs, "RawManifest", "config/manifest.rs"
        ),
        "requires": _extract_struct_fields(
            manifest_rs, "Requires", "config/manifest.rs"
        ),
        "judge": _extract_struct_fields(
            manifest_rs, "RawJudge", "config/manifest.rs"
        ),
        "metric_spec": _extract_struct_fields(
            manifest_rs, "RawMetricSpecObj", "config/manifest.rs"
        ),
        "objectives": _extract_objective_fields(manifest_rs),
        "referee_kinds": {
            "relay": {"kind"},
            "plateau": {"kind", "check_every_turns"},
        },
        "referee_cmd": {
            "command",
            "sandbox",
            "time_limit_seconds",
            "memory_bytes",
        },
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

    def validate_referee_value(rel: str, lineno: int, label: str, val):
        if isinstance(val, str):
            if val not in schemas["referee_kinds"]:
                errors.append(
                    f"{rel}:{lineno}: unknown {label} {val!r} in JSON example"
                )
            return
        if not isinstance(val, dict):
            errors.append(
                f"{rel}:{lineno}: invalid {label} {val!r} in JSON example"
            )
            return
        has_kind = "kind" in val
        has_command = "command" in val
        if has_kind and has_command:
            errors.append(
                f"{rel}:{lineno}: {label} cannot specify both 'kind' and 'command'"
            )
            return
        if not has_kind and not has_command:
            errors.append(
                f"{rel}:{lineno}: {label} must specify either 'kind' or 'command'"
            )
            return
        if has_kind:
            kind = val.get("kind")
            if kind not in schemas["referee_kinds"]:
                errors.append(
                    f"{rel}:{lineno}: unknown {label} kind {kind!r} in JSON example"
                )
                return
            errors.extend(
                _validate_keys(
                    rel,
                    lineno,
                    f"{label}({kind})",
                    val,
                    schemas["referee_kinds"][kind],
                )
            )
        else:
            errors.extend(
                _validate_keys(rel, lineno, label, val, schemas["referee_cmd"])
            )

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
        if kind == "pareto-frontier" and isinstance(obj.get("metrics"), dict):
            for m_name, m_val in obj["metrics"].items():
                if isinstance(m_val, dict):
                    errors.extend(
                        _validate_keys(
                            rel,
                            lineno,
                            f"objective.metrics.{m_name}",
                            m_val,
                            schemas["metric_spec"],
                        )
                    )
        if kind == "catalog" and isinstance(obj.get("rank"), dict):
            errors.extend(
                _validate_keys(
                    rel,
                    lineno,
                    "objective.rank",
                    obj["rank"],
                    schemas["metric_spec"],
                )
            )

    for path in targets:
        rel = path.relative_to(root).as_posix()
        text = path.read_text(encoding="utf-8")
        _, blocks = _split_markdown_fences(text)
        for lineno, lang, raw_block in blocks:
            if lang not in ("json", "jsonc"):
                continue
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
            elif "judge" in parsed and "objective" in parsed:
                errors.extend(
                    _validate_keys(
                        rel, lineno, "manifest.json", parsed, schemas["manifest"]
                    )
                )
                if isinstance(parsed.get("requires"), dict):
                    errors.extend(
                        _validate_keys(
                            rel,
                            lineno,
                            "manifest.json requires",
                            parsed["requires"],
                            schemas["requires"],
                        )
                    )
                if isinstance(parsed.get("judge"), dict):
                    errors.extend(
                        _validate_keys(
                            rel,
                            lineno,
                            "manifest.json judge",
                            parsed["judge"],
                            schemas["judge"],
                        )
                    )
                if isinstance(parsed.get("objective"), dict):
                    validate_objective_obj(rel, lineno, parsed["objective"])
                if "referee" in parsed:
                    validate_referee_value(
                        rel, lineno, "manifest.json referee", parsed["referee"]
                    )
            elif any(
                k in parsed
                for k in (
                    "package",
                    "agents",
                    "budget_dollars",
                    "judge_model",
                    "judge_budget_dollars",
                    "leg_dollars",
                    "stall_dollars",
                )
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
                for m_key in ("judge_model", "referee_model"):
                    if isinstance(parsed.get(m_key), dict):
                        errors.extend(
                            _validate_keys(
                                rel,
                                lineno,
                                f"config.json {m_key}",
                                parsed[m_key],
                                schemas["model_spec"],
                            )
                        )
                        if isinstance(parsed[m_key].get("prices"), dict):
                            errors.extend(
                                _validate_keys(
                                    rel,
                                    lineno,
                                    f"config.json {m_key}.prices",
                                    parsed[m_key]["prices"],
                                    schemas["prices"],
                                )
                            )
                if "referee" in parsed and parsed["referee"] is not None:
                    validate_referee_value(
                        rel, lineno, "config.json referee", parsed["referee"]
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
        prose, _ = _split_markdown_fences(full.read_text(encoding="utf-8"))
        for lineno, line in prose:
            stripped = line.strip()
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


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="check_surface.py")
    parser.add_argument("--root", type=Path, default=None)
    args = parser.parse_args(argv)
    root = args.root.resolve() if args.root is not None else default_root()
    errors = check_surface(root)
    if errors:
        for err in errors:
            print(f"surface: {err}", file=sys.stderr)
        return 1
    print("surface: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
