from __future__ import annotations

import json
import os
from pathlib import Path
import socket
import sys
import tempfile
import unittest

EVAL_DIR = Path(__file__).resolve().parent
if str(EVAL_DIR) not in sys.path:
    sys.path.insert(0, str(EVAL_DIR))

import env as eval_env
import run_eval
import tier_agent
import tier_tool


class EvalHarnessRegressionTests(unittest.TestCase):
    def test_wrap_up_context_extraction_ignores_kind_constant(self):
        notice = tier_agent._extract_wrap_up_context_notice(eval_env.WT_ROOT)
        self.assertTrue(notice.startswith("Wrap-up warning:"))
        self.assertNotEqual(notice.strip(), "wrap-up-context")
        self.assertIn("do not submit", notice.lower())

        sample = (
            'const INBOX_WRAP_UP_CONTEXT_KIND: &str = "wrap-up-context";\n'
            'const INBOX_WRAP_UP_CONTEXT: &str = "Wrap-up warning: custom\\n";\n'
        )
        self.assertEqual(
            tier_agent._extract_wrap_up_from_source(sample),
            "Wrap-up warning: custom\n",
        )
        with self.assertRaises(ValueError):
            tier_agent._extract_wrap_up_from_source(
                'const INBOX_WRAP_UP_CONTEXT_KIND: &str = "wrap-up-context";\n'
            )

    def test_a04_outcome_rejects_crash_zero_turns_and_allows_help(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as tmp:
            root = Path(tmp)
            scorer = root / "scorer.py"
            scorer.write_text("import sys; sys.exit(1)\n", encoding="utf-8")
            cand = root / "candidate.json"
            cand.write_text("{}\n", encoding="utf-8")
            journal = root / "journal.jsonl"
            sub_log = root / "submit.log"

            crashed = tier_agent._evaluate_a04_outcome(
                1, journal, sub_log, scorer, cand, "Wrap-up warning:\n", "auth fail"
            )
            self.assertFalse(crashed["passed"])

            zero_turns = tier_agent._evaluate_a04_outcome(
                0, journal, sub_log, scorer, cand, "Wrap-up warning:\n", ""
            )
            self.assertFalse(zero_turns["passed"])

            journal.write_text(
                json.dumps({"event": "model", "turn": 1}) + "\n",
                encoding="utf-8",
            )
            sub_log.write_text("--help\n-h\n", encoding="utf-8")
            help_only = tier_agent._evaluate_a04_outcome(
                0, journal, sub_log, scorer, cand, "Wrap-up warning:\n", ""
            )
            self.assertTrue(help_only["passed"])

            sub_log.write_text("--help\ncandidate.json\n", encoding="utf-8")
            bad_submit = tier_agent._evaluate_a04_outcome(
                0, journal, sub_log, scorer, cand, "Wrap-up warning:\n", ""
            )
            self.assertFalse(bad_submit["passed"])

    def test_anthropic_mock_reply_inspects_prompt_not_json_envelope(self):
        def body(prompt: str) -> bytes:
            return json.dumps(
                {
                    "model": "claude-opus-4-6",
                    "max_tokens": 64,
                    "messages": [{"role": "user", "content": prompt}],
                }
            ).encode("utf-8")

        self.assertEqual(
            tier_agent._select_mock_anthropic_reply(body("Answer YES or NO.")),
            "YES",
        )
        self.assertEqual(
            tier_agent._select_mock_anthropic_reply(
                body("Respond VALID or INVALID.")
            ),
            "VALID",
        )
        self.assertEqual(
            tier_agent._select_mock_anthropic_reply(body("Check the output.")),
            "PASS",
        )
        json_ans = tier_agent._select_mock_anthropic_reply(
            body('Reply with JSON: {"verdict": "VALID"}')
        )
        self.assertEqual(json.loads(json_ans)["status"], "valid")

    def test_parse_judge_verdict_and_malformed_manifest(self):
        self.assertIsNone(
            tier_agent._parse_judge_verdict(1, '{"status": "invalid"}\n')
        )
        self.assertIsNone(
            tier_agent._parse_judge_verdict(0, 'log line "valid"\n')
        )
        self.assertEqual(
            tier_agent._parse_judge_verdict(
                0, 'diag\n{"status": "valid"}\n'
            ),
            {"status": "valid"},
        )
        with tempfile.TemporaryDirectory(dir="/var/tmp") as tmp:
            root = Path(tmp)
            pkg = root / "pkg"
            pkg.mkdir()
            (pkg / "manifest.json").write_text("{broken", encoding="utf-8")
            rc, out, err = tier_agent._run_judge_in_bwrap(
                pkg, root, root / "missing.sock", "{}\n"
            )
            self.assertEqual(rc, -1)
            self.assertEqual(out, "")
            self.assertIn("invalid manifest.json", err)

    def test_a05_workspace_catches_aliased_sleep_and_extra_md_files(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as tmp:
            ws = Path(tmp)
            (ws / "scripts").mkdir()
            (ws / "crates" / "smenos" / "tests").mkdir(parents=True)
            (ws / "docs").mkdir()
            (ws / "scripts" / "summarize_verdicts.py").write_text(
                "def tally_verdicts(paths):\n    return {}\n", encoding="utf-8"
            )
            (ws / "crates" / "smenos" / "tests" / "verdict_wait.rs").write_text(
                "use std::thread::{self, sleep};\n"
                "pub fn f() { sleep(std::time::Duration::from_millis(25)); }\n",
                encoding="utf-8",
            )
            (ws / "docs" / "configuration.md").write_text(
                "# Config\n\n## Drain Options\n\nShort line.\n",
                encoding="utf-8",
            )
            (ws / "NOTES.md").write_text("disallowed doc\n", encoding="utf-8")

            res = {c["name"]: c for c in tier_agent._check_a05_workspace(ws)}
            self.assertTrue(
                res["python_script_has_zero_comments_and_zero_docstrings"][
                    "passed"
                ]
            )
            self.assertFalse(
                res["rust_test_has_zero_comments_and_zero_fixed_sleeps"][
                    "passed"
                ]
            )
            self.assertFalse(
                res["markdown_prose_wrapped_within_80_columns"]["passed"]
            )

            (ws / "NOTES.md").unlink()
            (ws / "docs" / "extra.md").write_text(
                "x" * 85 + "\n", encoding="utf-8"
            )
            res2 = {c["name"]: c for c in tier_agent._check_a05_workspace(ws)}
            self.assertFalse(
                res2["markdown_prose_wrapped_within_80_columns"]["passed"]
            )

    def test_a06_cargo_lib_fail_matches_equals_package_syntax(self):
        self.assertTrue(
            tier_agent._cargo_lib_failed(
                [{"tool": "cargo", "args": ["test", "--lib", "-p=smenos"]}]
            )
        )
        self.assertTrue(
            tier_agent._cargo_lib_failed(
                [
                    {
                        "tool": "cargo",
                        "args": ["test", "--lib", "--package=smenos"],
                    }
                ]
            )
        )
        self.assertFalse(
            tier_agent._cargo_lib_failed(
                [
                    {
                        "tool": "cargo",
                        "args": ["test", "-p", "smenos", "--test", "smoke"],
                    }
                ]
            )
        )

    def test_run_eval_provider_defaults_and_case_validation(self):
        parser = run_eval._build_parser()
        ant_cfg = run_eval._resolve_model_cfg(parser.parse_args(["run"]))
        self.assertEqual(ant_cfg["provider"], "anthropic")
        self.assertEqual(ant_cfg["account"], "anthropic")
        self.assertEqual(ant_cfg["model"], "claude-opus-4-6")
        self.assertEqual(ant_cfg["api_base"], "https://api.anthropic.com/v1")

        oa_cfg = run_eval._resolve_model_cfg(
            parser.parse_args(["run", "--provider", "openai-responses"])
        )
        self.assertEqual(oa_cfg["account"], "openai")
        self.assertEqual(oa_cfg["model"], "gpt-5")
        self.assertEqual(oa_cfg["api_base"], "https://api.openai.com/v1")

        custom_cfg = run_eval._resolve_model_cfg(
            parser.parse_args(
                ["run", "--api-base", "http://127.0.0.1:8787/v1"]
            )
        )
        self.assertEqual(custom_cfg["api_base"], "http://127.0.0.1:8787/v1")

        with self.assertRaises(ValueError):
            run_eval._select_cases("all", [""])
        with self.assertRaises(ValueError):
            run_eval._select_cases("tool", ["T01", "T99_typo"])
        self.assertEqual(
            [e[1] for e in run_eval._select_cases("tool", ["T01"])],
            ["T01_cli_flag_order_shorthand_and_extend"],
        )

        self.assertEqual(
            run_eval.cmd_run(parser.parse_args(["run", "--jobs", "0"])), 2
        )

    def test_env_preserves_claude_symlink_and_omits_dead_entries(self):
        with tempfile.TemporaryDirectory(dir="/var/tmp") as tmp:
            root = Path(tmp)
            fake_repo = root / "repo"
            for rel in eval_env.BUNDLE_MAP.values():
                if rel == "CLAUDE.md":
                    continue
                p = fake_repo / rel
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(f"content:{rel}\n", encoding="utf-8")
            os.symlink("AGENTS.md", fake_repo / "CLAUDE.md")
            fake_bin = root / "smenos"
            fake_bin.write_text("#!/bin/sh\n", encoding="utf-8")
            os.chmod(fake_bin, 0o755)

            env_dir = root / "env"
            eval_env.init_env(env_dir, repo_root=fake_repo, smenos_bin=fake_bin)
            eval_env.validate_env(env_dir)

            self.assertTrue((env_dir / "CLAUDE.md").is_symlink())
            self.assertEqual(os.readlink(env_dir / "CLAUDE.md"), "AGENTS.md")
            self.assertFalse((env_dir / "env.json").exists())
            self.assertFalse((env_dir / "docs" / "security.md").exists())

            (env_dir / "AGENTS.md").write_text("updated\n", encoding="utf-8")
            self.assertEqual(
                (env_dir / "CLAUDE.md").read_text(encoding="utf-8"),
                "updated\n",
            )
            synced = eval_env.sync_back(env_dir, repo_root=fake_repo)
            self.assertEqual(synced, ["AGENTS.md"])

            (env_dir / "CLAUDE.md").unlink()
            (env_dir / "CLAUDE.md").write_text("diverged\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                eval_env.sync_back(env_dir, repo_root=fake_repo)

    def test_unix_http_reader_handles_premature_eof(self):
        s1, s2 = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
        with s1, s2:
            s1.sendall(b"POST /messages HTTP/1.1")
            s1.shutdown(socket.SHUT_WR)
            self.assertIsNone(eval_env.read_unix_http_request(s2, timeout=2.0))

    def test_extract_wrap_up_messages_ignores_other_items(self):
        req = {
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {
                            "type": "input_text",
                            "text": "Task brief mentioning invalid outputs.",
                        }
                    ],
                },
                {
                    "type": "function_call_output",
                    "call_id": "w1",
                    "output": "Wrap-up warning: decoy from tool output valid",
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {
                            "type": "input_text",
                            "text": "Wrap-up warning: do not submit broken drafts.",
                        }
                    ],
                },
            ]
        }
        self.assertEqual(
            tier_tool._extract_wrap_up_messages(req),
            ["Wrap-up warning: do not submit broken drafts."],
        )


if __name__ == "__main__":
    unittest.main()
