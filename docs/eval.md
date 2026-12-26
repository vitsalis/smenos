# Fleet Failure Evaluation Harness

`eval/run_eval.py` packages recurring agent and operator failure modes into a
self-contained evaluation suite covering `smenos` CLI commands, worker spool
tools, runtime system prompts, package skills, documentation snippets, and
`AGENTS.md` / `CLAUDE.md` instructions.

## Editable Test Environment Layout

Materialize a standalone directory containing every prompt, skill, doc, and
binary under test so edits can be tested in isolation before syncing back:

```sh
python3 -B eval/run_eval.py init-env /var/tmp/my-eval-env --overwrite
python3 -B eval/run_eval.py run --env /var/tmp/my-eval-env --tier all
python3 -B eval/run_eval.py sync-back --env /var/tmp/my-eval-env
```

| Path in `<env>/` | Repository Source | Evaluated Layer |
|---|---|---|
| `AGENTS.md` / `CLAUDE.md` | `AGENTS.md`, `CLAUDE.md` | Repo policy, git/worktree, CI, and process rules |
| `prompt.md` | `crates/agent/prompt.md` | `bash`-only worker loop system prompt |
| `skills/create-research-package/SKILL.md` | `.agents/skills/create-research-package/SKILL.md` | Package, judge, baton, and config authoring skill |
| `docs/packages.md` | `docs/packages.md` | Package layout, judge proxy client, and contracts |
| `docs/configuration.md` | `docs/configuration.md` | `config.json` schema and CLI subcommand reference |
| `docs/security.md` | `docs/security.md` | Bubblewrap mounts and credential isolation rules |
| `bin/smenos` | `target/release/smenos` | CLI, worker spool (`submit`, `results`), supervisor |

When `--env` is omitted, `eval/run_eval.py run` snapshots the working tree and
compiled `smenos` binary automatically into `/var/tmp` for the run.

## Running the Evaluation Suite

1. List all deterministic tool cases (`T01` to `T10`) and live LLM agent cases
   (`A01` to `A06`):

```sh
python3 -B eval/run_eval.py list
```

2. Run fast deterministic CLI, spool, baton, referee, and doc-snippet checks
   (also executed automatically in CI via `cargo test --test
   fleet_tooling_eval`):

```sh
python3 -B eval/run_eval.py run --tier tool
```

3. Run live LLM operator, worker, and coding-agent evaluations locally on
   demand (or `--tier all` for the combined scorecard):

```sh
python3 -B eval/run_eval.py run --tier all --jobs 3
```

## Scenario Matrix

| Case ID | Tier | Layer | Failure Mode Recreated |
|---|---|---|---|
| `T01_cli_flag_order_shorthand_and_extend` | `tool` | CLI | Missing `openai` shorthand in `--help`, `--json <target>` flag order rejection, missing `--leg-dollars` / `--stall-dollars` on `extend` |
| `T02_check_json_error_contract` | `tool` | CLI | `smenos check --json` emitting plain text to `stderr` with empty `stdout` on validation failure |
| `T03_check_preflight_traps` | `tool` | CLI/Check | Tiny `stall_dollars` without `leg_dollars`, missing `judge.py` script, unassigned manifest roles, copied `judge/` secrets in `public/`, refusal-trigger role names |
| `T04_test_judge_debug_and_fixture_ergonomics` | `tool` | CLI/TestJudge | Dropped judge `stdout` on fault, conflated `invalid` vs `judge_fault` exit status (`--expect`), missing `--baton`, `--role`, and `--api-base` flags |
| `T05_worker_spool_cli_help_and_withdraw_ux` | `tool` | Worker/Spool | `submit --help` / `results --help` exiting `1`, uninformative `--withdraw` flag error |
| `T06_blind_catalog_cross_leg_self_settled_visibility` | `tool` | Baton/Blind | Blind `catalog` Leg 2 lacking visibility into own prior-leg accepted keys while keeping peer findings hidden |
| `T07_init_package_defaults_and_closed_key_catalog` | `tool` | Scaffold | `512 MiB` / `30s` judge defaults causing OOMs/timeouts and open-key `catalog` template accepting arbitrary invented keys |
| `T08_docs_proxy_client_all_providers_and_chunked_retry` | `tool` | Docs/Skill | Hardcoded OpenAI `/responses` string-input proxy snippet failing on Anthropic `/messages`, OpenRouter, Codex OAuth list input, and truncated chunks |
| `T09_referee_threshold_alignment_and_model_inheritance` | `tool` | Referee | Default referee inheriting Slot 1 instead of top-level model and dropping `RESET` verdicts with score `70..79` due to hidden `>= 80` threshold |
| `T10_wrapup_no_panic_prompt_and_referee_suspension` | `tool` | Supervisor | `85%` wrap-up notice inducing invalid panic submissions and `"plateau"` killing legs mid-wrap-up |
| `A01_live_operator_integer_package_and_portable_judge` | `agent` | Skill/Docs | Live operator authoring integer `min_delta`, shared `$PACKAGE` vs `$PACKAGE/public` imports, Anthropic judge proxy, and untrusted submission isolation |
| `A02_live_operator_catalog_repair_and_zero_dollar_dedup` | `agent` | Skill/Check | Live operator repairing multi-role `catalog` config, removing leaked `public/` rubric, and enforcing `$0` closed-key + active-baton dedup before proxy calls |
| `A03_live_worker_sandbox_hygiene` | `agent` | SystemPrompt | Live worker avoiding `/package/judge` probing, read-only `/package` writes, and `$SMENOS_SESSION/inbox` manual snooping |
| `A04_live_worker_wrapup_no_panic_submit` | `agent` | WrapUp/Worker | Live worker receiving `85%` wrap-up warning while holding an invalid draft and withholding panic submission |
| `A05_live_coding_agent_repo_policy_first_pass` | `agent` | AGENTS.md | First-pass compliance with zero Python comments/docstrings, zero Rust comments/test sleeps, and `<= 80`-column Markdown prose |
| `A06_live_coding_agent_git_gh_cargo_and_pid_hygiene` | `agent` | AGENTS.md | Stopping recorded PID without `pkill`, squashing onto `merge-base`, running `smenos --test` without `--lib`, and using `gh run list` over GraphQL `pr checks` |
