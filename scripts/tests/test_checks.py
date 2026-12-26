import contextlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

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
        self.assertEqual(
            comments[1][1], "/* outer /* nested */ still comment */"
        )

    def test_rust_lexer_numeric_ranges_methods_and_use_capture_bounds(self):
        range_code = 'pub fn f() { for _ in 0..fs::read("a").unwrap().len() {} }\n'
        range_tokens = [
            (k, v) for k, v, _, _ in check_policy.lex_rust(range_code)
        ]
        self.assertIn(("number", "0"), range_tokens)
        self.assertIn(("ident", "fs"), range_tokens)
        self.assertEqual(
            check_boundaries._count_untrusted_fs(
                [v for k, v in range_tokens if k in ("ident", "punct")]
            ),
            1,
        )

        tuple_code = (
            "use std::io::Read;\n"
            "pub fn g(mut x: (&[u8],)) {\n"
            "    let mut b = Vec::new();\n"
            "    let _ = x.0.read_to_end(&mut b);\n"
            "}\n"
        )
        tuple_tokens = [
            (k, v) for k, v, _, _ in check_policy.lex_rust(tuple_code)
        ]
        self.assertIn(("number", "0"), tuple_tokens)
        self.assertIn(("ident", "read_to_end"), tuple_tokens)
        self.assertEqual(
            check_boundaries._count_unbounded_read_to_end(
                [
                    v
                    for k, v in tuple_tokens
                    if k in ("ident", "punct", "number")
                ]
            ),
            1,
        )

        literal_code = "let _ = (0.05, 1.5_f64.abs(), 1e-5.abs(), 0xff_u8.to_be_bytes(), 1. + 2., 0..=10);\n"
        literal_tokens = [
            (k, v) for k, v, _, _ in check_policy.lex_rust(literal_code)
        ]
        self.assertIn(("number", "0.05"), literal_tokens)
        self.assertIn(("number", "1.5_f64"), literal_tokens)
        self.assertIn(("ident", "abs"), literal_tokens)
        self.assertIn(("number", "1e-5"), literal_tokens)
        self.assertIn(("number", "0xff_u8"), literal_tokens)
        self.assertIn(("ident", "to_be_bytes"), literal_tokens)
        self.assertIn(("number", "1."), literal_tokens)
        self.assertIn(("number", "2."), literal_tokens)
        self.assertIn(("number", "10"), literal_tokens)

        use_bound_code = (
            "pub fn f<'a>() -> impl Iterator<Item = ()> + use<'a> {\n"
            '    let _ = fs::read("a");\n'
            "    std::iter::empty()\n"
            "}\n"
            "pub fn h() -> impl Iterator<Item = ()> + use<> {\n"
            '    let _ = fs::read("b");\n'
            "    std::iter::empty()\n"
            "}\n"
        )
        use_vals = [
            v
            for k, v, _, _ in check_policy.lex_rust(use_bound_code)
            if k in ("ident", "punct")
        ]
        self.assertEqual(check_boundaries._count_untrusted_fs(use_vals), 2)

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
        self.assertEqual(check_policy.scan_shell_comments(clean_sh), [])

        after_ansi_bad = (
            "#!/usr/bin/env bash\n"
            "x=$'it\\'s closed'\n"
            + "# comment after ansi quote must be caught\n"
        )
        self.assertEqual(
            check_policy.scan_shell_comments(after_ansi_bad),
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
            check_policy.scan_shell_comments(after_heredoc_bad),
            [(5, 1)],
        )

        bad_sh = (
            "#!/usr/bin/env bash\n"
            "echo ok " + "# inline comment\n"
        )
        self.assertEqual(check_policy.scan_shell_comments(bad_sh), [(2, 9)])

        semi_sh = "#!/usr/bin/env bash\necho ok;" + "#after semicolon\n"
        self.assertEqual(check_policy.scan_shell_comments(semi_sh), [(2, 9)])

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

        for snippet, want in [
            ('#!/usr/bin/env bash\nx="$(echo "a # b")"\n', []),
            (
                '#!/usr/bin/env bash\nx="$(\n  '
                + '# comment inside cmdsub\n  echo ok\n)"\n',
                [(3, 3)],
            ),
            ("#!/usr/bin/env bash\nx=\"$(echo '\"')\"\n" + "# after\n", [(3, 1)]),
            (
                "#!/usr/bin/env bash\n(( x = 1 << 2 ))\n" + "# after arith\n",
                [(3, 1)],
            ),
            (
                "#!/usr/bin/env bash\nfor ((i = 1; i < 1 << 4; i++)); do\n"
                '  echo "$i"\ndone\n'
                + "# after for\n",
                [(5, 1)],
            ),
            (
                '#!/usr/bin/env bash\ncat <<< "a # b"\n' + "# after herestring\n",
                [(3, 1)],
            ),
        ]:
            with self.subTest(shell=snippet):
                self.assertEqual(check_policy.scan_shell_comments(snippet), want)

        for snippet, want in [
            ('FOO = "hello ' + '# make comment"\n', [(1, 14)]),
            ("MSG = don't stop " + "# can't stop\n", [(1, 18)]),
            (
                "t:\n\t@"
                + "# hidden\n\t-"
                + "# hidden2\n\t+"
                + "# hidden3\n\t@-"
                + "# hidden4\n",
                [(2, 3), (3, 3), (4, 3), (5, 4)],
            ),
            ('t:\n\t@echo "a # b"\n\t@echo foo#bar\n', []),
        ]:
            with self.subTest(makefile=snippet):
                self.assertEqual(check_policy.scan_makefile_comments(snippet), want)

    def test_toml_and_yaml_comments_respect_4_5_quotes_and_yaml_apostrophes(self):
        clean_toml = (
            '[package]\n'
            'name = "demo#not-comment"\n'
            "literal = 'also # not a comment'\n"
            'multi = """\n'
            '# inside multiline basic string\n'
            '"""\n'
        )
        self.assertEqual(check_policy.scan_toml_comments(clean_toml), [])

        four_quote_toml = 'a = """hello""""\n' + "# comment after 4-quote close\n"
        self.assertEqual(
            check_policy.scan_toml_comments(four_quote_toml),
            [(2, 1)],
        )

        five_quote_toml = 'a = """hello"""""\n' + "# comment after 5-quote close\n"
        self.assertEqual(
            check_policy.scan_toml_comments(five_quote_toml),
            [(2, 1)],
        )

        four_single_toml = "a = '''hello''''\n" + "# comment after 4-single close\n"
        self.assertEqual(
            check_policy.scan_toml_comments(four_single_toml),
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
        self.assertEqual(check_policy.scan_yaml_comments(clean_yaml), [])

        apostrophe_yaml_bad = (
            "name: don't stop\n"
            + "# yaml comment after apostrophe must be caught\n"
        )
        self.assertEqual(
            check_policy.scan_yaml_comments(apostrophe_yaml_bad),
            [(2, 1)],
        )

        trailing_yaml_bad = "url: http://example.com/a#frag " + "# real comment\n"
        self.assertEqual(
            check_policy.scan_yaml_comments(trailing_yaml_bad),
            [(1, 32)],
        )

        for snippet, want in [
            ('title: say "hi\n' + "# missed yaml comment\n", [(2, 1)]),
            ("title: the '90s\n" + "# missed yaml comment\n", [(2, 1)]),
            ("msg: |\n  " + "# literal inside block\n", []),
            ('msg: |\n  say "hi\n' + "# real yaml comment\n", [(3, 1)]),
            (
                "msg: | "
                + "# header comment\n  "
                + "# literal\n"
                + "# after block\n",
                [(1, 8), (3, 1)],
            ),
            (
                "steps:\n  - run: |\n      "
                + "# shell comment\n    env:\n      A: 1 "
                + "# yaml comment\n",
                [(5, 12)],
            ),
        ]:
            with self.subTest(yaml=snippet):
                self.assertEqual(check_policy.scan_yaml_comments(snippet), want)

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
            base_cargo = (
                '[workspace]\n'
                'resolver = "3"\n'
                'members = ["crates/a"]\n'
                '[workspace.dependencies]\n'
                'serde = "=1.0.230"\n'
            )
            (root / "Cargo.toml").write_text(base_cargo, encoding="utf-8")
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
                base_cargo
                + '[patch.crates-io]\n'
                + 'serde = { path = "vendor/serde" }\n',
                encoding="utf-8",
            )
            patch_errs = check_policy.check_repo(root)
            self.assertTrue(any("patch" in err for err in patch_errs))

            (root / "Cargo.toml").write_text(
                base_cargo
                + '[replace]\n'
                + '"serde:1.0.230" = { path = "vendor/serde" }\n',
                encoding="utf-8",
            )
            replace_errs = check_policy.check_repo(root)
            self.assertTrue(any("replace" in err for err in replace_errs))

            (root / "Cargo.toml").write_text(
                base_cargo
                + '[target."cfg(unix)".dependencies]\n'
                + 'libc = "^0.2"\n',
                encoding="utf-8",
            )
            target_errs = check_policy.check_repo(root)
            self.assertTrue(any("libc" in err for err in target_errs))

            (root / "Cargo.toml").write_text(base_cargo, encoding="utf-8")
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

            (root / "crates" / "a" / "src" / "lib.rs").write_text(
                "pub fn ok() -> u32 { 1 }\n",
                encoding="utf-8",
            )
            (root / "Cargo.toml").write_text("[workspace\n", encoding="utf-8")
            (root / "crates" / "a" / "Cargo.toml").write_text(
                '[package]\nname = "a"\nversion = "0.1.0"\nedition = "2024"\n'
                '[dependencies]\nfoo = "1.0"\n',
                encoding="utf-8",
            )
            broken_toml_errs = check_policy.check_repo(root)
            root_toml_errs = [
                e for e in broken_toml_errs if e.startswith("Cargo.toml: invalid TOML:")
            ]
            self.assertEqual(len(root_toml_errs), 1, broken_toml_errs)
            self.assertTrue(
                any("crates/a/Cargo.toml" in e and "foo" in e for e in broken_toml_errs),
                broken_toml_errs,
            )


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
            self.assertTrue(
                any(
                    "untrusted_fs" in err and "has 2 occurrence(s)" in err
                    for err in fs_errs
                ),
                fs_errs,
            )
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
                    "use std::io::Read;\n"
                    "pub fn bad_zero_arg_take(x: &mut Custom) {\n"
                    "    let mut buf = Vec::new();\n"
                    "    let _ = x.take().read_to_end(&mut buf);\n"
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
            self.assertTrue(
                any(
                    "read_to_string" in err and ".with_config().limit()" in err
                    for err in unbounded_errs
                ),
                unbounded_errs,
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
            collected = check_test_sleeps.collect_test_sleeps(root)
            self.assertEqual(
                collected,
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
                },
            )

            (e2e / "main.rs").write_text(
                'fn t() {\n'
                '    let a = "sleep 0.01";\n'
                '    let b = "sleep 0.02";\n'
                '    let _ = (a, b);\n'
                '}\n',
                encoding="utf-8",
            )
            shell_errs = check_test_sleeps.check_test_sleeps(root, baseline)
            self.assertTrue(any("shell_sleep" in err for err in shell_errs))

            (src / "worker.rs").write_text(
                'pub fn prod() {\n'
                '    std::thread::sleep(std::time::Duration::from_millis(10));\n'
                '}\n'
                '#[cfg(test)]\n'
                'mod tests {\n'
                '    fn helper() {\n'
                '        std::thread::sleep(std::time::Duration::from_millis(5));\n'
                '        std::thread::sleep(std::time::Duration::from_millis(5));\n'
                '    }\n'
                '}\n',
                encoding="utf-8",
            )
            cfg_test_errs = check_test_sleeps.check_test_sleeps(root, baseline)
            self.assertTrue(
                any(
                    "thread_sleep" in err and "worker.rs" in err
                    for err in cfg_test_errs
                ),
                cfg_test_errs,
            )

            (src / "worker.rs").write_text(
                '#[cfg(test)]\n'
                'use std::collections::{HashMap, HashSet};\n'
                '#[cfg(test)]\n'
                'mod tests {\n'
                '    fn helper() {\n'
                '        std::thread::sleep(std::time::Duration::from_millis(5));\n'
                '    }\n'
                '}\n',
                encoding="utf-8",
            )
            self.assertEqual(
                check_test_sleeps.collect_test_sleeps(root)["thread_sleep"].get(
                    "crates/smenos/src/worker.rs"
                ),
                1,
            )

            (src / "worker.rs").write_text(
                'pub struct Config {\n'
                '    pub a: u32,\n'
                '    #[cfg(test)]\n'
                '    pub test_only: bool\n'
                '}\n'
                'pub fn prod() {\n'
                '    std::thread::sleep(std::time::Duration::from_millis(10));\n'
                '}\n',
                encoding="utf-8",
            )
            self.assertNotIn(
                "crates/smenos/src/worker.rs",
                check_test_sleeps.collect_test_sleeps(root)["thread_sleep"],
            )

            (src / "worker.rs").write_text(
                'pub struct Config {\n'
                '    #[cfg(test)]\n'
                '    pub test_only: bool,\n'
                '    pub a: u32,\n'
                '}\n'
                'pub fn prod() {\n'
                '    std::thread::sleep(std::time::Duration::from_millis(10));\n'
                '}\n',
                encoding="utf-8",
            )
            self.assertNotIn(
                "crates/smenos/src/worker.rs",
                check_test_sleeps.collect_test_sleeps(root)["thread_sleep"],
            )

            (src / "worker.rs").write_text(
                '#[cfg(test)]\n'
                'pub fn helper<T, U>() where T: Clone, U: Copy {\n'
                '    std::thread::sleep(std::time::Duration::from_millis(5));\n'
                '}\n',
                encoding="utf-8",
            )
            self.assertEqual(
                check_test_sleeps.collect_test_sleeps(root)["thread_sleep"].get(
                    "crates/smenos/src/worker.rs"
                ),
                1,
            )

            (src / "worker.rs").write_text(
                'pub const S: &str = "a\x0cb";\n'
                'pub const U: &str = "a\u2028b";\n'
                '#[cfg(test)]\n'
                'mod tests {\n'
                '    const C: &str = r#"{"minutes": 0.01}"#;\n'
                '}\n',
                encoding="utf-8",
            )
            self.assertEqual(
                check_test_sleeps.collect_test_sleeps(root)["sub_3s_minutes"].get(
                    "crates/smenos/src/worker.rs"
                ),
                1,
            )
            (src / "worker.rs").unlink()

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
    def test_real_repository_passes_lock_metrics(self):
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
            for rel in [
                "crates/smenos/src/main.rs",
                "crates/smenos/src/cli.rs",
                "crates/smenos/src/config.rs",
                "crates/smenos/src/config/manifest.rs",
                "crates/smenos/src/events.rs",
                "docs/configuration.md",
                "docs/packages.md",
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
            errs = check_surface.check_surface(root, files=["README.md"])
            self.assertTrue(any("80" in err for err in errs))
            self.assertTrue(any("bogus_key" in err for err in errs))

    def test_surface_cli_parity_jsonc_placeholders_referee_and_schema_errors(self):
        cleaned = check_surface._strip_jsonc_comments(
            '{"package": "<dir>", "brief": "<run>/brief.md"} // inline\n'
        )
        self.assertEqual(
            json.loads(cleaned),
            {"package": "<dir>", "brief": "<run>/brief.md"},
        )

        with self.assertRaises(ValueError) as ctx:
            check_surface._extract_objective_fields("")
        self.assertIn("config/manifest.rs", str(ctx.exception))

        with self.assertRaises(ValueError) as struct_ctx:
            check_surface._extract_struct_fields(
                "", "RawManifest", "config/manifest.rs"
            )
        self.assertIn("config/manifest.rs", str(struct_ctx.exception))

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs").mkdir()
            (root / "crates" / "smenos" / "src" / "config").mkdir(parents=True)
            for rel in [
                "crates/smenos/src/main.rs",
                "crates/smenos/src/cli.rs",
                "crates/smenos/src/config.rs",
                "crates/smenos/src/config/manifest.rs",
                "docs/configuration.md",
            ]:
                (root / rel).write_text(
                    (REPO_ROOT / rel).read_text(encoding="utf-8"),
                    encoding="utf-8",
                )

            cli_no_init = (
                root / "crates" / "smenos" / "src" / "cli.rs"
            ).read_text(encoding="utf-8").replace("smenos init <", "smenos setup <")
            (root / "crates" / "smenos" / "src" / "cli.rs").write_text(
                cli_no_init, encoding="utf-8"
            )
            md_no_init = (root / "docs" / "configuration.md").read_text(
                encoding="utf-8"
            ).replace("smenos init ", "smenos setup ").replace(
                "smenos init`", "smenos setup`"
            )
            (root / "docs" / "configuration.md").write_text(
                md_no_init, encoding="utf-8"
            )
            init_errs = check_surface.check_cli_subcommands(root)
            self.assertTrue(
                any("subcommand 'init' missing from USAGE" in e for e in init_errs),
                init_errs,
            )
            self.assertTrue(
                any("subcommand `smenos init` is not documented" in e for e in init_errs),
                init_errs,
            )

            (root / "crates" / "smenos" / "src" / "config.rs").write_text(
                (REPO_ROOT / "crates" / "smenos" / "src" / "config.rs").read_text(
                    encoding="utf-8"
                )
                + '\npub const EXTRA_CMD: &str = "extra";\n',
                encoding="utf-8",
            )
            main_with_or = (
                REPO_ROOT / "crates" / "smenos" / "src" / "main.rs"
            ).read_text(encoding="utf-8").replace(
                "if command == RUN_COMMAND || command == CONTINUE_COMMAND",
                "if command == RUN_COMMAND || command == EXTRA_CMD",
                1,
            )
            (root / "crates" / "smenos" / "src" / "main.rs").write_text(
                main_with_or, encoding="utf-8"
            )
            or_errs = check_surface.check_cli_subcommands(root)
            self.assertTrue(
                any("subcommand 'extra' missing from USAGE" in e for e in or_errs),
                or_errs,
            )

            for bad_ref in [
                {"kind": "relay"},
                {"kind": "relay", "check_every_turns": 25},
                {"kind": "plateau", "check_every_turns": 25},
                {"kind": "bogus"},
                {},
                {"check_every_turns": 25},
                {"kind": "relay", "command": "./ref.sh"},
                "plateau",
                "bogus",
                123,
                None,
            ]:
                with self.subTest(manifest_referee=bad_ref):
                    (root / "README.md").write_text(
                        "```json\n"
                        + json.dumps(
                            {
                                "judge": {"command": "./judge.sh"},
                                "objective": {
                                    "kind": "single-direction",
                                    "direction": "maximize",
                                },
                                "referee": bad_ref,
                            }
                        )
                        + "\n```\n",
                        encoding="utf-8",
                    )
                    ref_errs = check_surface.check_doc_json_blocks(root)
                    self.assertEqual(
                        len(ref_errs), 1, f"expected 1 error for {bad_ref!r}: {ref_errs}"
                    )
                    self.assertIn("referee", ref_errs[0])

            for good_ref in [
                "relay",
                {"command": "./ref.sh"},
                {"command": "./ref.sh", "scope": "slot", "check_every_turns": 25},
                {"command": "./ref.sh", "scope": "swarm", "every_seconds": 30},
            ]:
                with self.subTest(manifest_referee=good_ref):
                    (root / "README.md").write_text(
                        "```json\n"
                        + json.dumps(
                            {
                                "judge": {"command": "./judge.sh"},
                                "objective": {
                                    "kind": "single-direction",
                                    "direction": "maximize",
                                },
                                "referee": good_ref,
                            }
                        )
                        + "\n```\n",
                        encoding="utf-8",
                    )
                    self.assertEqual(
                        check_surface.check_doc_json_blocks(root),
                        [],
                        f"expected valid for {good_ref!r}",
                    )

            (root / "README.md").write_text(
                "```json\n"
                + json.dumps(
                    {
                        "package": "../pkg",
                        "agents": 1,
                        "referee": "bogus",
                    }
                )
                + "\n```\n",
                encoding="utf-8",
            )
            cfg_ref_errs = check_surface.check_doc_json_blocks(root)
            self.assertEqual(len(cfg_ref_errs), 1, cfg_ref_errs)
            self.assertIn("config.json referee", cfg_ref_errs[0])

            (root / "README.md").write_text(
                "```json\n"
                + json.dumps(
                    {
                        "package": "../pkg",
                        "agents": 1,
                        "referee": None,
                    }
                )
                + "\n```\n",
                encoding="utf-8",
            )
            self.assertEqual(check_surface.check_doc_json_blocks(root), [])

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

            missing_bin = root / "missing-smenos"
            missing_errs = metrics.check_metrics(
                root,
                baseline,
                release=False,
                binary_path=missing_bin,
            )
            self.assertEqual(len(missing_errs), 1, missing_errs)
            self.assertIn("not found", missing_errs[0])
            err_buf = io.StringIO()
            with contextlib.redirect_stderr(err_buf):
                rc = metrics.main(
                    [
                        "--root",
                        str(root),
                        "--baseline",
                        str(baseline),
                        "--binary",
                        str(missing_bin),
                    ]
                )
            self.assertEqual(rc, 1)
            self.assertIn("not found", err_buf.getvalue())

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
        self.assertEqual(
            check.select_test_packages({"eval/tier_tool.py"}),
            ["smenos"],
        )
        self.assertEqual(
            check.select_test_packages({"docs/packages.md"}),
            ["smenos"],
        )

        with tempfile.TemporaryDirectory() as tmp:
            target_root = Path(tmp) / "sub"
            target_root.mkdir()
            recorded = []

            def fake_run_step(name, cmd, cwd):
                recorded.append((name, cmd, cwd))
                return True

            with mock.patch.object(check, "_run_step", side_effect=fake_run_step):
                rc = check.main(["--lint-only", "--root", str(target_root)])
            self.assertEqual(rc, 0)
            resolved = str(target_root.resolve())
            for step_name in ("policy", "boundaries", "surface", "test-sleeps"):
                step_cmd = next(c for n, c, _ in recorded if n == step_name)
                self.assertIn("--root", step_cmd, step_name)
                self.assertEqual(
                    step_cmd[step_cmd.index("--root") + 1], resolved, step_name
                )

        with tempfile.TemporaryDirectory() as tmp:
            no_git = Path(tmp)
            self.assertIsNone(check.changed_files(no_git))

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
