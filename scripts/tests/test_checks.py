import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parents[1]
REPO_ROOT = SCRIPTS_DIR.parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import check
import check_boundaries
import check_policy
import check_surface
import check_test_sleeps
import metrics


class PolicyLexerTests(unittest.TestCase):
    def test_rust_lexer_catches_line_and_nested_block_comments(self):
        code = (
            'fn main() {\n'
            '    let a = " // not a comment /* neither */ ";\n'
            '    let b = r#" // raw string /* still string */ "#;\n'
            '    let c = br##" // byte raw "/* ok */" "##;\n'
            '    let d = cr#" // c raw "#;\n'
            "    let q = '\"';\n"
            "    let sl = '/';\n"
            "    let sq = '\\'';\n"
            '    fn life<\'a>(x: &\'a str) -> &\'a str { "// ok" }\n'
            '    let x = 1;//inline comment\n'
            '    let y = 2;/* outer /* nested */ still comment */ + 3;\n'
            '}\n'
        )
        comments = [tok for tok in check_policy.lex_rust(code) if tok[0] == "comment"]
        self.assertEqual(len(comments), 2)
        self.assertEqual(comments[0][2], 10)
        self.assertEqual(comments[1][2], 11)

    def test_rust_lexer_allows_clean_code_with_strings_and_lifetimes(self):
        code = (
            'pub fn sample<\'a>(input: &\'a str) -> &\'a str {\n'
            '    let escaped = "escaped \\" // still inside string";\n'
            '    let raw = r"http://127.0.0.1:8080/*path*/";\n'
            "    let ch = '#';\n"
            '    let _ = (escaped, raw, ch);\n'
            '    input\n'
            '}\n'
        )
        comments = [tok for tok in check_policy.lex_rust(code) if tok[0] == "comment"]
        self.assertEqual(comments, [])

    def test_python_ban_catches_comments_and_docstrings_allows_shebang(self):
        clean = (
            "#!/usr/bin/env python3\n"
            "def add(a, b):\n"
            '    label = "# not a comment"\n'
            "    return f'{label}: {a + b}'\n"
        )
        self.assertEqual(check_policy.scan_python_violations(clean, "ok.py"), [])

        with_comment = (
            "#!/usr/bin/env python3\n"
            "x = 1  " + "# trailing comment\n"
        )
        errs = check_policy.scan_python_violations(with_comment, "bad_comment.py")
        self.assertEqual(len(errs), 1)
        self.assertIn("bad_comment.py:2", errs[0])

        for kind, snippet in [
            ("module", '"""module doc"""\nx = 1\n'),
            ("class", 'class Box:\n    """class doc"""\n    pass\n'),
            ("func", 'def run():\n    "func doc"\n    return 1\n'),
            ("async_func", 'async def arun():\n    """async doc"""\n    return 1\n'),
            ("empty_doc", 'def empty():\n    """"""\n    return 1\n'),
        ]:
            with self.subTest(kind=kind):
                doc_errs = check_policy.scan_python_violations(snippet, f"{kind}.py")
                self.assertEqual(len(doc_errs), 1)

    def test_shell_and_makefile_comments_heredocs_ansi_quotes_and_midword_hash(self):
        clean_sh = (
            "#!/usr/bin/env bash\n"
            "set -euo pipefail\n"
            'msg="# inside double quotes"\n'
            "raw='# inside single quotes'\n"
            "ansi=$'it\\'s # inside ansi-c single quotes'\n"
            'trimmed="${msg#prefix}"\n'
            'count="${#trimmed}"\n'
            "url=http://localhost:8080/a#frag\n"
            "hex=$((16#ff))\n"
            'argc="$#"\n'
            "cat <<'EOF' >/dev/null\n"
            + "# inside heredoc body is data, don't treat as shell comment\n"
            + "EOF\n"
            + 'printf "%s %s %s %s %s\\n" "$raw" "$ansi" "$count" "$url" "$hex"\n'
        )
        self.assertEqual(
            check_policy.scan_shell_comments(clean_sh, allow_shebang=True), []
        )

        after_ansi_bad = (
            "#!/usr/bin/env bash\n"
            "x=$'it\\'s closed'\n"
            + "# comment after ansi quote must be caught\n"
        )
        self.assertEqual(
            check_policy.scan_shell_comments(after_ansi_bad, allow_shebang=True),
            [(3, 1)],
        )

        after_heredoc_bad = (
            "#!/usr/bin/env bash\n"
            "cat <<EOF\n"
            "don't blind after heredoc\n"
            "EOF\n"
            + "# comment after heredoc\n"
        )
        self.assertEqual(
            check_policy.scan_shell_comments(after_heredoc_bad, allow_shebang=True),
            [(5, 1)],
        )

        bad_sh = (
            "#!/usr/bin/env bash\n"
            "echo ok " + "# inline comment\n"
        )
        self.assertEqual(
            check_policy.scan_shell_comments(bad_sh, allow_shebang=True), [(2, 9)]
        )

        semi_sh = "#!/usr/bin/env bash\necho ok;" + "#after semicolon\n"
        self.assertEqual(
            check_policy.scan_shell_comments(semi_sh, allow_shebang=True), [(2, 9)]
        )

        bad_make = "check:\n\tpython3 scripts/check.py " + "# comment\n"
        self.assertEqual(
            check_policy.scan_makefile_comments(bad_make), [(2, 27)]
        )

        apostrophe_make = (
            "NOTE = don't stop\n"
            + "# comment on next line must not be blinded by apostrophe\n"
        )
        self.assertEqual(
            check_policy.scan_makefile_comments(apostrophe_make), [(2, 1)]
        )

    def test_toml_and_yaml_comments_respect_4_5_quotes_and_yaml_apostrophes(self):
        clean_toml = (
            '[package]\n'
            'name = "demo#not-comment"\n'
            "literal = 'also # not a comment'\n"
            'multi = """\n'
            '# inside multiline basic string\n'
            '"""\n'
        )
        self.assertEqual(
            check_policy.scan_toml_yaml_comments(clean_toml, is_toml=True), []
        )

        four_quote_toml = 'a = """hello""""\n' + "# comment after 4-quote close\n"
        self.assertEqual(
            check_policy.scan_toml_yaml_comments(four_quote_toml, is_toml=True),
            [(2, 1)],
        )

        five_quote_toml = 'a = """hello"""""\n' + "# comment after 5-quote close\n"
        self.assertEqual(
            check_policy.scan_toml_yaml_comments(five_quote_toml, is_toml=True),
            [(2, 1)],
        )

        four_single_toml = "a = '''hello''''\n" + "# comment after 4-single close\n"
        self.assertEqual(
            check_policy.scan_toml_yaml_comments(four_single_toml, is_toml=True),
            [(2, 1)],
        )

        clean_yaml = (
            "name: don't stop\n"
            "url: http://example.com/path#frag\n"
            "jobs:\n"
            "  build:\n"
            "    env:\n"
            '      PATTERN: "a#b"\n'
            "      OTHER: 'c#d'\n"
        )
        self.assertEqual(
            check_policy.scan_toml_yaml_comments(clean_yaml, is_toml=False), []
        )

        apostrophe_yaml_bad = (
            "name: don't stop\n"
            + "# yaml comment after apostrophe must be caught\n"
        )
        self.assertEqual(
            check_policy.scan_toml_yaml_comments(
                apostrophe_yaml_bad, is_toml=False
            ),
            [(2, 1)],
        )

        trailing_yaml_bad = "url: http://example.com/a#frag " + "# real comment\n"
        self.assertEqual(
            check_policy.scan_toml_yaml_comments(trailing_yaml_bad, is_toml=False),
            [(1, 32)],
        )

    def test_deleted_tracked_files_and_cargo_pins_patch_replace_and_legacy_env(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            subprocess.run(
                ["git", "config", "user.email", "test@example.com"],
                cwd=root,
                check=True,
            )
            subprocess.run(
                ["git", "config", "user.name", "Test"],
                cwd=root,
                check=True,
            )
            (root / "Cargo.toml").write_text(
                '[workspace]\n'
                'resolver = "3"\n'
                'members = ["crates/a"]\n'
                '[workspace.dependencies]\n'
                'serde = "=1.0.230"\n',
                encoding="utf-8",
            )
            (root / "crates" / "a" / "src").mkdir(parents=True)
            (root / "crates" / "a" / "Cargo.toml").write_text(
                '[package]\n'
                'name = "a"\n'
                'version = "0.1.0"\n'
                'edition = "2024"\n'
                '[dependencies]\n'
                'serde.workspace = true\n',
                encoding="utf-8",
            )
            (root / "crates" / "a" / "src" / "lib.rs").write_text(
                "pub fn ok() -> u32 { 1 }\n",
                encoding="utf-8",
            )
            transient = root / "crates" / "a" / "src" / "gone.rs"
            transient.write_text("pub fn gone() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=root, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=root, check=True)
            transient.unlink()

            listed = check_policy.list_repo_files(root)
            self.assertNotIn("crates/a/src/gone.rs", listed)
            self.assertEqual(check_policy.check_repo(root), [])

            (root / "Cargo.toml").write_text(
                '[workspace]\n'
                'resolver = "3"\n'
                'members = ["crates/a"]\n'
                '[workspace.dependencies]\n'
                'serde = "=1.0.230"\n'
                '[patch.crates-io]\n'
                'serde = { path = "vendor/serde" }\n',
                encoding="utf-8",
            )
            patch_errs = check_policy.check_repo(root)
            self.assertTrue(any("patch" in err for err in patch_errs))

            (root / "Cargo.toml").write_text(
                '[workspace]\n'
                'resolver = "3"\n'
                'members = ["crates/a"]\n'
                '[workspace.dependencies]\n'
                'serde = "=1.0.230"\n'
                '[replace]\n'
                '"serde:1.0.230" = { path = "vendor/serde" }\n',
                encoding="utf-8",
            )
            replace_errs = check_policy.check_repo(root)
            self.assertTrue(any("replace" in err for err in replace_errs))

            (root / "Cargo.toml").write_text(
                '[workspace]\n'
                'resolver = "3"\n'
                'members = ["crates/a"]\n'
                '[workspace.dependencies]\n'
                'serde = "=1.0.230"\n'
                '[target."cfg(unix)".dependencies]\n'
                'libc = "^0.2"\n',
                encoding="utf-8",
            )
            target_errs = check_policy.check_repo(root)
            self.assertTrue(any("libc" in err for err in target_errs))

            (root / "Cargo.toml").write_text(
                '[workspace]\n'
                'resolver = "3"\n'
                'members = ["crates/a"]\n'
                '[workspace.dependencies]\n'
                'serde = "=1.0.230"\n',
                encoding="utf-8",
            )
            (root / "NOTES.md").write_text("extra doc\n", encoding="utf-8")
            doc_errs = check_policy.check_repo(root)
            self.assertTrue(any("NOTES.md" in err for err in doc_errs))
            (root / "NOTES.md").unlink()

            bad_env = "SWARM" + "_RUN"
            (root / "crates" / "a" / "src" / "lib.rs").write_text(
                f'pub const BAD: &str = "{bad_env}";\n',
                encoding="utf-8",
            )
            env_errs = check_policy.check_repo(root)
            self.assertTrue(any("legacy" in err for err in env_errs))


class BoundaryRatchetTests(unittest.TestCase):
    def test_boundaries_ratchet_new_files_aliases_cfg_attr_and_safety_lints(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            smenos_src = root / "crates" / "smenos" / "src"
            smenos_src.mkdir(parents=True)
            (smenos_src / "fs_safe.rs").write_text(
                'use std::fs::File;\n'
                'pub fn allowed_in_fs_safe() { let _ = File::open("a"); }\n',
                encoding="utf-8",
            )
            (smenos_src / "status.rs").write_text(
                'use std::fs::File;\n'
                'pub fn open_it() {\n'
                '    let _ = File::open("a");\n'
                '    let _ = "File::open in string ignored";\n'
                '}\n',
                encoding="utf-8",
            )
            (smenos_src / "sandbox.rs").write_text(
                'use std::process::Command;\n'
                'pub fn spawn_ok() { let _ = Command::new("bwrap"); }\n',
                encoding="utf-8",
            )
            (smenos_src / "judge.rs").write_text(
                '#[allow(clippy::too_many_arguments)]\n'
                'pub fn run() {}\n',
                encoding="utf-8",
            )
            baseline = root / "boundaries.json"
            baseline.write_text(
                json.dumps(
                    {
                        "untrusted_fs": {"crates/smenos/src/status.rs": 2},
                        "direct_command_spawn": {},
                        "allow_attributes": {"crates/smenos/src/judge.rs": 1},
                        "file_lines_max": 1500,
                        "file_lines_ceiling": {},
                    }
                ),
                encoding="utf-8",
            )
            self.assertEqual(check_boundaries.check_boundaries(root, baseline), [])

            self.assertEqual(
                check_boundaries.check_boundaries(root, baseline, write=True), []
            )
            updated = json.loads(baseline.read_text(encoding="utf-8"))
            self.assertEqual(
                updated["untrusted_fs"], {"crates/smenos/src/status.rs": 1}
            )

            (smenos_src / "new_split.rs").write_text(
                'use std::fs::{File as F, read as r};\n'
                'pub fn sneak() {\n'
                '    let _ = F::options();\n'
                '    let _ = r("x");\n'
                '}\n',
                encoding="utf-8",
            )
            fs_errs = check_boundaries.check_boundaries(root, baseline)
            self.assertTrue(any("untrusted_fs" in err for err in fs_errs))
            (smenos_src / "new_split.rs").unlink()

            (smenos_src / "judge.rs").write_text(
                'use std::process::Command as ProcCmd;\n'
                '#[allow(clippy::too_many_arguments)]\n'
                'pub fn run() { let _ = ProcCmd::new("sh"); }\n',
                encoding="utf-8",
            )
            cmd_errs = check_boundaries.check_boundaries(root, baseline)
            self.assertTrue(any("direct_command_spawn" in err for err in cmd_errs))

            (smenos_src / "judge.rs").write_text(
                '#[allow(clippy::too_many_arguments)]\n'
                '#[cfg_attr(unix, allow(dead_code))]\n'
                'pub fn run() {}\n',
                encoding="utf-8",
            )
            cfg_attr_errs = check_boundaries.check_boundaries(root, baseline)
            self.assertTrue(any("allow_attributes" in err for err in cfg_attr_errs))

            (smenos_src / "judge.rs").write_text(
                '#[allow(clippy::too_many_arguments)]\n'
                '#[expect(clippy::unwrap_used, reason = "sneak")]\n'
                'pub fn run() {}\n',
                encoding="utf-8",
            )
            lint_errs = check_boundaries.check_boundaries(root, baseline)
            self.assertTrue(any("unwrap_used" in err for err in lint_errs))

            (smenos_src / "judge.rs").write_text(
                '#[allow(clippy::too_many_arguments)]\n'
                'pub fn run() {}\n',
                encoding="utf-8",
            )
            big_lines = "\n".join("pub fn f() {}" for _ in range(1501)) + "\n"
            (smenos_src / "sandbox.rs").write_text(big_lines, encoding="utf-8")
            line_errs = check_boundaries.check_boundaries(root, baseline)
            self.assertTrue(any("1500" in err for err in line_errs))

            (smenos_src / "sandbox.rs").write_text(
                "use std::io::Read;\n"
                "pub fn ok_bounded(mut f: &[u8]) {\n"
                "    let mut buf = Vec::new();\n"
                "    let _ = f.by_ref().take(64).read_to_end(&mut buf);\n"
                "}\n",
                encoding="utf-8",
            )
            self.assertEqual(check_boundaries.check_boundaries(root, baseline), [])

            agent_src = root / "crates" / "agent" / "src"
            agent_src.mkdir(parents=True)
            for bad_case in [
                (
                    "use std::io::Read;\n"
                    "pub fn bad_prev_stmt(mut f: &[u8]) {\n"
                    "    let mut buf = Vec::new();\n"
                    "    let _ = f.take(1);\n"
                    "    let _ = f.read_to_end(&mut buf);\n"
                    "}\n"
                ),
                (
                    "use std::io::Read;\n"
                    "pub fn bad_tuple(mut x: &[u8], mut f: &[u8]) {\n"
                    "    let mut buf = Vec::new();\n"
                    "    let _ = (x.take(1), f.read_to_end(&mut buf));\n"
                    "}\n"
                ),
                (
                    "use std::io::Read;\n"
                    "pub fn bad_option_take(mut s: Option<u8>, mut f: &[u8]) {\n"
                    "    let mut buf = Vec::new();\n"
                    "    let _ = s.take().is_some() && f.read_to_end(&mut buf).is_ok();\n"
                    "}\n"
                ),
                (
                    "pub fn bad_zero_arg_take<T: Default>(x: &mut Option<&[u8]>) {\n"
                    "    let mut buf = Vec::new();\n"
                    "    let _ = std::io::Read::read_to_end(&mut x.take().unwrap_or_default(), &mut buf);\n"
                    "}\n"
                ),
                (
                    "pub fn bad_ufcs(mut f: &[u8]) {\n"
                    "    let mut buf = Vec::new();\n"
                    "    let _ = std::io::Read::read_to_end(&mut f, &mut buf);\n"
                    "}\n"
                ),
                (
                    "use std::io::Read;\n"
                    "pub fn bad_read_to_string(mut f: &[u8]) {\n"
                    "    let mut s = String::new();\n"
                    "    let _ = f.read_to_string(&mut s);\n"
                    "}\n"
                ),
            ]:
                (agent_src / "lib.rs").write_text(bad_case, encoding="utf-8")
                unbounded_errs = check_boundaries.check_boundaries(root, baseline)
                self.assertTrue(
                    any("unbounded_read_to_end" in err for err in unbounded_errs),
                    bad_case,
                )

            (agent_src / "lib.rs").write_text(
                "use std::io::Read;\n"
                "pub fn good_bounded(mut f: &[u8]) {\n"
                "    let mut buf = Vec::new();\n"
                "    let mut s = String::new();\n"
                "    let _ = f.by_ref().take(128).read_to_end(&mut buf);\n"
                "    let _ = f.take(64).read_to_string(&mut s);\n"
                "}\n",
                encoding="utf-8",
            )
            self.assertEqual(check_boundaries.check_boundaries(root, baseline), [])


class TestSleepRatchetTests(unittest.TestCase):
    def test_sleeps_aliases_and_sub_3s_minutes_ratchet(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            e2e = root / "crates" / "smenos" / "tests" / "end_to_end"
            src = root / "crates" / "smenos" / "src"
            e2e.mkdir(parents=True)
            src.mkdir(parents=True)
            (e2e / "main.rs").write_text(
                'fn t() {\n'
                '    std::thread::sleep(std::time::Duration::from_millis(10));\n'
                '    let script = "until [ -e ok ]; do sleep 0.02; done";\n'
                '    let cfg = r#"{"minutes": 0.02}"#;\n'
                '    let _ = (script, cfg);\n'
                '}\n',
                encoding="utf-8",
            )
            (src / "worker.rs").write_text(
                'pub fn prod() {\n'
                '    std::thread::sleep(std::time::Duration::from_millis(10));\n'
                '}\n'
                '#[cfg(test)]\n'
                'mod tests {\n'
                '    fn helper() {\n'
                '        std::thread::sleep(std::time::Duration::from_millis(5));\n'
                '    }\n'
                '}\n',
                encoding="utf-8",
            )
            baseline = root / "test_sleeps.json"
            baseline.write_text(
                json.dumps(
                    {
                        "thread_sleep": {
                            "crates/smenos/tests/end_to_end/main.rs": 1,
                            "crates/smenos/src/worker.rs": 1,
                        },
                        "shell_sleep": {
                            "crates/smenos/tests/end_to_end/main.rs": 1,
                        },
                        "sub_3s_minutes": {
                            "crates/smenos/tests/end_to_end/main.rs": 1,
                        },
                    }
                ),
                encoding="utf-8",
            )
            self.assertEqual(
                check_test_sleeps.check_test_sleeps(root, baseline), []
            )

            (e2e / "main.rs").write_text(
                'fn t() {\n'
                '    let cfg = swarm.with("minutes", json!(0.01));\n'
                '    let cfg2 = swarm.with("minutes", json!(0.04));\n'
                '    let _ = (cfg, cfg2);\n'
                '}\n',
                encoding="utf-8",
            )
            errs = check_test_sleeps.check_test_sleeps(root, baseline)
            self.assertTrue(any("sub_3s_minutes" in err for err in errs))

            (e2e / "main.rs").write_text(
                'use std::thread::{self as th, sleep as snooze};\n'
                'fn t() {\n'
                '    th::sleep(std::time::Duration::from_millis(5));\n'
                '    snooze(std::time::Duration::from_millis(5));\n'
                '}\n',
                encoding="utf-8",
            )
            alias_errs = check_test_sleeps.check_test_sleeps(root, baseline)
            self.assertTrue(any("thread_sleep" in err for err in alias_errs))


class SurfaceAndMetricsTests(unittest.TestCase):
    def test_real_repository_passes_policy_boundaries_sleeps_surface_and_lock_metrics(self):
        self.assertEqual(check_policy.check_repo(REPO_ROOT), [])
        self.assertEqual(
            check_boundaries.check_boundaries(
                REPO_ROOT, SCRIPTS_DIR / "baselines" / "boundaries.json"
            ),
            [],
        )
        self.assertEqual(
            check_test_sleeps.check_test_sleeps(
                REPO_ROOT, SCRIPTS_DIR / "baselines" / "test_sleeps.json"
            ),
            [],
        )
        self.assertEqual(check_surface.check_surface(REPO_ROOT), [])
        self.assertEqual(
            metrics.check_metrics(
                REPO_ROOT, SCRIPTS_DIR / "baselines" / "metrics.json"
            ),
            [],
        )

    def test_gitignore_protects_auth_variants_without_ignoring_author_or_authority(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            (root / ".gitignore").write_text(
                (REPO_ROOT / ".gitignore").read_text(encoding="utf-8"),
                encoding="utf-8",
            )
            for must_ignore in [
                "auth.json",
                "auth.json.lock",
                "auth2.json",
                "auth2.json.lock",
                "openai-auth.json",
                "openai-auth.json.lock",
                "my_auth.json",
                "foo.auth.json",
                "oauth.json",
                "oauth2.json",
                "chatgpt-oauth.json",
                "accounts/openai/auth.json",
            ]:
                res = subprocess.run(
                    ["git", "check-ignore", "-q", must_ignore],
                    cwd=root,
                )
                self.assertEqual(res.returncode, 0, must_ignore)

            for must_keep in [
                "author.json",
                "authority.json",
                "crates/smenos/author.json",
            ]:
                res = subprocess.run(
                    ["git", "check-ignore", "-q", must_keep],
                    cwd=root,
                )
                self.assertNotEqual(res.returncode, 0, must_keep)

    def test_surface_rejects_unknown_json_keys_and_long_prose_lines(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs").mkdir()
            (root / "crates" / "smenos" / "src" / "config").mkdir(parents=True)
            (root / "crates" / "agent").mkdir(parents=True)
            for rel in [
                "crates/smenos/src/main.rs",
                "crates/smenos/src/cli.rs",
                "crates/smenos/src/config.rs",
                "crates/smenos/src/config/manifest.rs",
                "crates/smenos/src/events.rs",
                "crates/smenos/src/supervise.rs",
                "crates/agent/prompt.md",
                "docs/configuration.md",
                "docs/packages.md",
                "docs/security.md",
            ]:
                (root / rel).write_text(
                    (REPO_ROOT / rel).read_text(encoding="utf-8"),
                    encoding="utf-8",
                )
            (root / "README.md").write_text(
                "# Title\n\n"
                + ("word " * 20).strip()
                + "\n\n```json\n"
                + json.dumps(
                    {
                        "package": "../pkg",
                        "agents": 1,
                        "model": "gpt-5",
                        "minutes": 5,
                        "budget_dollars": 5,
                        "prices": {"input": 1, "cached_input": 0, "output": 1},
                        "bogus_key": True,
                    }
                )
                + "\n```\n",
                encoding="utf-8",
            )
            errs = check_surface.check_surface(
                root,
                files=[
                    "README.md",
                    "docs/configuration.md",
                    "docs/packages.md",
                    "docs/security.md",
                    "crates/agent/prompt.md",
                ],
            )
            self.assertTrue(any("80" in err for err in errs))
            self.assertTrue(any("bogus_key" in err for err in errs))

    def test_surface_rejects_undocumented_run_event_variant_without_const(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs").mkdir()
            (root / "crates" / "smenos" / "src").mkdir(parents=True)
            events_src = (
                REPO_ROOT / "crates" / "smenos" / "src" / "events.rs"
            ).read_text(encoding="utf-8")
            config_md = (REPO_ROOT / "docs" / "configuration.md").read_text(
                encoding="utf-8"
            )
            (root / "docs" / "configuration.md").write_text(
                config_md, encoding="utf-8"
            )
            injected = events_src.replace(
                "pub enum RunEvent {\n",
                "pub enum RunEvent {\n"
                "    UndocumentedProbe { agent: u32 },\n"
                '    #[serde(rename = "renamed_probe")]\n'
                "    CustomProbe,\n",
                1,
            )
            self.assertNotEqual(injected, events_src)
            (root / "crates" / "smenos" / "src" / "events.rs").write_text(
                injected, encoding="utf-8"
            )
            errs = check_surface.check_journal_events(root)
            self.assertTrue(
                any(
                    "RunEvent variant `undocumented_probe` has no matching EVENT_* constant"
                    in err
                    for err in errs
                ),
                errs,
            )
            self.assertTrue(
                any(
                    "supervisor journal event `undocumented_probe` is not documented"
                    in err
                    for err in errs
                ),
                errs,
            )
            self.assertTrue(
                any(
                    "RunEvent variant `renamed_probe` has no matching EVENT_* constant"
                    in err
                    for err in errs
                ),
                errs,
            )
            self.assertTrue(
                any(
                    "supervisor journal event `renamed_probe` is not documented"
                    in err
                    for err in errs
                ),
                errs,
            )

    def test_metrics_release_check_and_summary(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Cargo.lock").write_text(
                'version = 4\n\n'
                '[[package]]\nname = "a"\nversion = "0.1.0"\n\n'
                '[[package]]\nname = "b"\nversion = "0.1.0"\n\n'
                '[[package]]\nname = "b"\nversion = "0.2.0"\n',
                encoding="utf-8",
            )
            fake_bin = root / "smenos"
            fake_bin.write_text(
                "#!/usr/bin/env bash\nprintf 'smenos 0.1.0\\n'\n",
                encoding="utf-8",
            )
            os.chmod(fake_bin, 0o755)
            baseline = root / "metrics.json"
            baseline.write_text(
                json.dumps(
                    {
                        "max_cargo_lock_packages": 3,
                        "max_duplicate_crates": 1,
                        "duplicate_crates": {"b": 2},
                        "max_release_binary_bytes": 1024,
                    }
                ),
                encoding="utf-8",
            )
            summary = root / "summary.md"
            errs = metrics.check_metrics(
                root,
                baseline,
                release=True,
                summary_path=summary,
                binary_path=fake_bin,
            )
            self.assertEqual(errs, [])
            rendered = summary.read_text(encoding="utf-8")
            self.assertIn("| Metric |", rendered)
            self.assertIn("Cargo.lock", rendered)

            baseline.write_text(
                json.dumps(
                    {
                        "max_cargo_lock_packages": 2,
                        "max_duplicate_crates": 0,
                        "duplicate_crates": {},
                        "max_release_binary_bytes": 10,
                    }
                ),
                encoding="utf-8",
            )
            fail_errs = metrics.check_metrics(
                root,
                baseline,
                release=True,
                binary_path=fake_bin,
            )
            self.assertEqual(len(fail_errs), 3)

    def test_diff_scoped_package_selection_fail_closed_and_no_renames(self):
        self.assertEqual(
            check.select_test_packages(None), ["agent", "smenos"]
        )
        self.assertEqual(
            check.select_test_packages({"README.md", "scripts/check.py"}), []
        )
        self.assertEqual(
            check.select_test_packages({"crates/smenos/src/status.rs"}),
            ["smenos"],
        )
        self.assertEqual(
            check.select_test_packages({"crates/agent/tests/end_to_end/main.rs"}),
            ["agent"],
        )
        self.assertEqual(
            check.select_test_packages({"crates/agent/src/model.rs"}),
            ["agent", "smenos"],
        )
        self.assertEqual(
            check.select_test_packages({"Cargo.toml"}),
            ["agent", "smenos"],
        )

        with tempfile.TemporaryDirectory() as tmp:
            no_git = Path(tmp)
            self.assertIsNone(check.changed_files(no_git))
            self.assertEqual(
                check.select_test_packages(check.changed_files(no_git)),
                ["agent", "smenos"],
            )

        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            subprocess.run(["git", "init", "-q", "-b", "feature"], cwd=repo, check=True)
            subprocess.run(
                ["git", "config", "user.email", "test@example.com"],
                cwd=repo,
                check=True,
            )
            subprocess.run(
                ["git", "config", "user.name", "Test"],
                cwd=repo,
                check=True,
            )
            (repo / "README.md").write_text("hi\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "init"], cwd=repo, check=True)
            self.assertIsNone(check.changed_files(repo))

            subprocess.run(["git", "branch", "main"], cwd=repo, check=True)
            (repo / "crates" / "agent" / "tests").mkdir(parents=True)
            old_file = repo / "crates" / "agent" / "tests" / "moved.rs"
            old_file.write_text("fn moved_test() {}\n", encoding="utf-8")
            subprocess.run(["git", "add", "."], cwd=repo, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "add agent test"], cwd=repo, check=True
            )
            subprocess.run(["git", "branch", "-f", "main", "HEAD"], cwd=repo, check=True)

            (repo / "docs").mkdir()
            subprocess.run(
                ["git", "mv", "crates/agent/tests/moved.rs", "docs/moved.rs"],
                cwd=repo,
                check=True,
            )
            touched = check.changed_files(repo)
            self.assertIsNotNone(touched)
            self.assertIn("crates/agent/tests/moved.rs", touched)
            self.assertEqual(check.select_test_packages(touched), ["agent"])


if __name__ == "__main__":
    unittest.main()
