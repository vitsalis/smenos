# Configuration and CLI Reference

`smenos` ships as a single executable (`smenos`) containing both the host swarm
supervisor and the standalone `bash`-only worker loop (`smenos agent run`). This
document specifies `<run>/config.json`, named credential accounts, `roles`,
`judge_proxy`, `relay`, and all CLI subcommands.

## Minimal and Progressive `config.json`

A minimal `<run>/config.json` requires seven keys (`provider` is optional and
defaults to `"openai-responses"`):

```json
{
  "package": "./my-problem",
  "agents": 4,
  "provider": "anthropic",
  "model": "claude-opus-4-6",
  "minutes": 30,
  "budget_dollars": 25,
  "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 }
}
```

Path fields in `config.json` (`package`, `auth_file`, `agent_program`,
`agent_prompt`, `operating_principle`, and `roles[*].brief`) accept absolute
paths, `~/` home-relative paths, and relative paths such as `"./my-problem"`.
Any unknown key, invalid value, failed host preflight check, or malformed
package refuses the run before any agent starts.

### Top-Level `config.json` Keys

| Key | Default | Meaning |
|---|---|---|
| `package` | required | Path to the [problem package](packages.md) directory. |
| `agents` | required | Number of worker agent slots (`>= 1`). |
| `provider` | `"openai-responses"` | Default model adapter: `"openai-responses"`, `"anthropic"`, or `"openrouter"`. Overridable per role. |
| `model` | required | Default model identifier called by workers; non-empty. Overridable per role. |
| `minutes` | required | Part duration in minutes (`> 0`; fractions allowed). |
| `budget_dollars` | required | Cumulative worker + referee spend cap in USD (`> 0`). Zero-priced subscription roles (`prices` all `0`) do not count toward `budget_dollars`. |
| `prices` | required | `{ "input", "cached_input", "output" }` in USD per million tokens (`>= 0`). Overridable per role. |
| `account` | from `provider` | Named credential account (`"openai"`, `"anthropic"`, or `"openrouter"` by default) resolved under `~/.config/smenos/accounts/<account>/auth.json`. Mutually exclusive with `auth_file`. Overridable per role. |
| `auth_file` | none | Explicit path to a credential JSON file whose parent directory exists. Mutually exclusive with `account`. Overridable per role. |
| `sandbox` | `"bwrap"` | `"bwrap"` confines filesystem, PIDs, and network (by default) and proxies credentials on the host; `"none"` runs workers with host user access (see [security.md](security.md)). |
| `allow_host_network` | `false` | When `true` under `"sandbox": "bwrap"`, omits `--unshare-net` for workers (overridable per role) while keeping credentials on the host and judges `--unshare-net`. Refused with `"sandbox": "none"`. |
| `reasoning_effort` | `"high"` | Default reasoning effort requested by workers; non-empty. Overridable per role. |
| `api_base` | from `provider` | Model API base URL (`https://api.openai.com/v1`, `https://api.anthropic.com/v1`, or `https://openrouter.ai/api/v1`). Overridable per role. |
| `auth_base` | `"https://auth.openai.com"` | `"openai-responses"` only: OAuth token-refresh base URL. Refused on other providers. Overridable per role. |
| `max_output_tokens` | `32768` on `"anthropic"`, unset otherwise | Positive output-token cap. Required above zero for `"anthropic"` (defaults to `32768` when omitted); optional on `"openai-responses"` and `"openrouter"`. Overridable per role. |
| `agent_program` | current `smenos` binary | Executable started for each worker slot in `agents/<n>/work/` with `stdin` closed. |
| `agent_prompt` | built-in `prompt.md` | Optional path overriding the built-in ~200-word mechanics-only system prompt (`crates/agent/prompt.md`). |
| `judge_concurrency` | `1` | Parallel `command` judgment limit (`>= 1`). Values above `1` require `recheck` in `judge.json` whenever `judge.json` sets `"mount_results": true`. |
| `max_pending_per_agent` | `1` | Maximum unstarted queued submissions (`preflight_pending` or `pending`, `>= 1`) one `(agent, leg)` may hold at once; submitting at the cap retracts that leg's oldest unstarted submission with `replaced_by`. |
| `isolated` | `false` | When `true`, omits the read-only objective baton directory (`record/`, `frontier/`, or `catalog/`) from `"bwrap"` agent sandboxes and `task.md` while maintaining the baton on the host. |
| `restarts_max` | `3` | Maximum failed-process restarts for one agent within `restart_window_minutes` (`0` disables restarts). Fresh-transcript API rejections stop the agent immediately without consuming restarts. |
| `restart_window_minutes` | `60` | Sliding window in minutes (`> 0`; fractions allowed) for `restarts_max`. |
| `continue_minutes_min` | `2` | Minimum minutes remaining (`>= 0`) required to send a continuation after an agent exits `status 0`. |
| `continue_wait_seconds` | `10` | Base backoff in seconds before continuing an agent that exited `status 0` in under `4 * continue_wait_seconds` or with `0` tool calls, and before failure restarts; doubles up to 32x on streaks. Inbox arrival wakes a waiting continue immediately; `0` disables backoff. |
| `continue_message` | none | Non-empty custom continuation inbox message (normalized to end with `\n`), replacing the default `Continue.` / `The run continues.` text. |
| `end_warning_minutes` | `0` | Minutes before the deadline (`0` disables; positive values must be `< minutes`) when active agents receive an inbox warning. |
| `operating_principle` | none | Non-blank UTF-8 text file prepended to every agent's `task.md` before any role `brief`. |
| `agent_memory_bytes` | none | Per-agent memory limit in bytes (`> 0`) enforced via `systemd-run --user --scope` (`MemoryMax`, `MemorySwapMax=0`). |
| `roles` | none | Non-empty list of role groups whose `count` values (`>= 1`) sum to `agents` (see [Worker Roles](#worker-roles)). |
| `judge_proxy` | none | Non-empty map of host-authenticated model proxy sockets mounted into `"bwrap"` judge `command` and `recheck` stages (see [Judge Proxy Endpoints](#judge-proxy-endpoints)). |
| `relay` | none | Clean-artifact leg loop and stateless host Two-Gate Referee settings (see [Relay Loop and Two-Gate Referee](#relay-loop-and-two-gate-referee)). |

### Pass-Through Agent Session Keys

Top-level `config.json` also accepts the agent loop limits below and writes them
into each slot's `agents/<n>/config.json` alongside `provider`, `model`,
`reasoning_effort`, `api_base`, `max_output_tokens`, `workdir`, and either
`proxy_socket` (`"bwrap"`) or `auth_file` / `auth_base` (`"none"`):

| Key | Default | Meaning |
|---|---|---|
| `bash_timeout_seconds` | `120` | Default `bash -lc` command timeout in seconds (`> 0`) when the model omits `timeout_seconds`. |
| `bash_timeout_seconds_max` | `300` | Maximum `timeout_seconds` (`>= bash_timeout_seconds`) the model may request on one `bash` call. |
| `bash_output_bytes_max` | `40000` | Maximum combined output bytes returned inline; larger output is middle-truncated and saved in full to a session file named in the tool result. |
| `context_window_tokens` | `272000` | Maximum context tokens (`> 0`) allowed after a turn; without `relay`, exceeding it resets the transcript from `task.md` while keeping `work/` and saving the prior transcript file. |
| `model_call_seconds_max` | `900` | Timeout in seconds (`> 0`) for one streaming model call or OAuth token refresh. |
| `retries` | `3` | Transient-error retry limit per model call (lost connections are retried without consuming this counter). |
| `retry_wait_seconds` | `10` | Pause in seconds before each retry. |
| `refusals_max` | `3` | Maximum API transcript-rejection recoveries (last-turn tool-output rollback or neutral reset from `task.md`) before failing (`0` fails immediately). |

## Named Credential Accounts and Providers

`smenos auth` stores named credentials under `$SMENOS_CONFIG_DIR/accounts/`,
`$XDG_CONFIG_HOME/smenos/accounts/`, or `~/.config/smenos/accounts/`: each
account lives in its own `0700` directory as a `0600` `auth.json` file.

| Provider (`provider`) | Default `account` | Default `api_base` + path | Credential formats & behavior |
|---|---|---|---|
| `"openai-responses"` | `"openai"` | `https://api.openai.com/v1/responses` | Accepts either a static OpenAI API key (`{"api_key": "sk-..."}`, optional `expires_at`) via `smenos auth login openai` or ChatGPT OAuth (`{"access_token", "refresh_token", "client_id", "expires_at"}`) via `smenos auth login openai --chatgpt --client-id <id>`. Sends `Authorization: Bearer <token>`, `reasoning.effort`, and encrypted reasoning items. OAuth tokens within 5 minutes of `expires_at` lock `<auth_file>.lock`, refresh at `<auth_base>/api/accounts/oauth/token`, and atomically rewrite `auth.json` (`0600`), preserving extra keys. |
| `"anthropic"` | `"anthropic"` | `https://api.anthropic.com/v1/messages` | Static key (`{"api_key": "sk-ant-..."}`, optional `expires_at`) via `smenos auth login anthropic`. Sends `x-api-key: <api_key>`, requires positive `max_output_tokens` (default `32768`), disables thinking on `"none"` or `"off"`, and enables adaptive thinking (`output_config.effort`) for other `reasoning_effort` values. |
| `"openrouter"` | `"openrouter"` | `https://openrouter.ai/api/v1/chat/completions` | Static key (`{"api_key": "sk-or-v1-..."}`, optional `expires_at`) via `smenos auth login openrouter`. Sends `Authorization: Bearer <api_key>`, `stream_options.include_usage`, and `reasoning.effort` (`"none"` when `"none"` or `"off"`), omitting `max_tokens` unless `max_output_tokens` is set. |

### Multi-Account Quota Sharding

Create additional accounts for any provider with `--account <name>`:

```sh
smenos auth login anthropic --account anthropic-2
smenos auth login anthropic --account anthropic-judge
smenos auth list
smenos auth remove anthropic-2
```

When an agent receives a provider quota or subscription usage-limit response,
the supervisor quiesces only slots sharing that canonical `(provider,
auth_file)` identity (`agent_quiesced`); roles bound to other accounts continue
running, and the run ends with `usage_limit` only if no active workers remain.
Assigning `judge_proxy` its own account prevents worker bursts from starving
LLM-backed judges.

## Worker Roles

`roles` partitions `1..=agents` into contiguous groups whose `count` values sum
to `agents`:

- `name`: Required, non-empty, not `"-"`, no whitespace or control characters.
- `count`: Required integer (`>= 1`).
- `brief`: Optional regular UTF-8 file (non-blank, not a symlink, outside any
  credential directory) appended to `task.md` under `## Brief`.
- Optional per-role overrides: `provider`, `account` or `auth_file` (mutually
  exclusive), `model`, `reasoning_effort`, `api_base`, `auth_base`,
  `max_output_tokens`, `prices`, and `allow_host_network`.
- When a role switches `provider` away from the top-level `provider`, `model` is
  required on that role; `api_base`, `account` (unless `auth_file` is given),
  and `"anthropic"` `max_output_tokens` (`32768`) default from the role's
  `provider` rather than inheriting the top-level provider's values.

## Judge Proxy Endpoints

`judge_proxy` maps endpoint names (`1..=64` characters matching
`[a-z0-9][a-z0-9_-]*`, with distinct uppercased `SMENOS_PROXY_SOCKET_<NAME>`
names) to host-authenticated upstream endpoints mounted read-only at
`/run/smenos-proxy/<name>.sock` inside `"bwrap"` judge `command` and `recheck`
stages (never inside `preflight` or workers):

| Field of `judge_proxy.<name>` | Default | Meaning |
|---|---|---|
| `provider` | `"openai-responses"` | `"openai-responses"`, `"anthropic"`, or `"openrouter"`. |
| `account` | from `provider` | Named credential account; mutually exclusive with `auth_file`. |
| `auth_file` | none | Explicit credential JSON path; mutually exclusive with `account`. |
| `api_base` | from `provider` | Upstream base URL without query or fragment. |
| `auth_base` | `"https://auth.openai.com"` | OAuth refresh URL (`"openai-responses"` only). |
| `timeout_seconds` | `judge.time_limit_seconds` | Per-request upstream timeout in seconds (`> 0`). |

Inside `command` and `recheck`, `smenos` exports `SMENOS_PROXY_SOCKET_<UPPER>`
(hyphens converted to `_`), `SMENOS_PROXY_SOCKETS` (JSON map `{ "<name>":
"/run/smenos-proxy/<name>.sock" }`), and `SMENOS_PROXY_SOCKET` (set when
`judge_proxy` defines a single endpoint or one named `"default"`).

## Relay Loop and Two-Gate Referee

Setting `relay` in `config.json` divides each worker's run into clean-workspace
legs supervised from the host:

| Key of `relay` | Default | Meaning |
|---|---|---|
| `leg_budget_dollars` | required | Maximum worker spend per leg (`> 0`); reaching 100% triggers a `"leg_budget"` reset. |
| `leg_cap_warning_percent` | `0` | Integer `0..=99`; reaching this percentage of `leg_budget_dollars` or `context_window_tokens` below 100% delivers one `leg_cap_warning` wrap-up inbox notice (`0` disables). |
| `plateau_threshold` | `80` | Minimum `plateau_score` (`1..=100`) required for a Two-Gate `"RESET"` verdict to reset the leg. |
| `min_tool_calls` | `8` | Minimum `bash` calls (`>= 1`) in the current leg before qualitative referee checks run. |
| `referee_interval_seconds` | `720` | Wall-clock seconds (`>= 1`) after which new tool calls trigger a referee check even without `+5%` context growth. |
| `referee_reasoning_effort` | `"medium"` | Non-empty reasoning effort used for stateless host referee and stretch-target calls. |
| `stretch_targets` | `false` | `"single-direction"` only: injects a rotated `tight` / `medium` / `bold` numeric target into `task.md` on leg 2+ once a valid record exists. |
| `hint_first_leg` | `false` | Requires `"stretch_targets": true`: also injects a stretch target on leg 1 when `<package>/record/` seeds a valid `result 0`. |

Relay execution enforces three mechanisms:

1. **Hard caps and staging deferral**: Reaching 100% of `leg_budget_dollars`
   (`"leg_budget"`) or `context_window_tokens` (`"context_window"`), or exiting
   a resumed turn with `status 0`, `0` tool calls, and no unsettled submission
   (`"idle_turn"`), latches a leg reset. If an active `submit` `.tmp` staging
   directory is making strictly increasing byte progress within
   `bash_timeout_seconds`, reset waits for that staging write to finish.
2. **Stateless Two-Gate Referee**: Once a leg has at least `min_tool_calls`,
   clears the stall headroom floor (`min(stalls, 4) * 10%` of
   `context_window_tokens`, where `stalls` is `pool_consecutive_stalls / agents`
   on shared runs or per-agent under `"isolated": true`), and holds no unsettled
   submission in `preflight`, `command`, or `recheck`, the host runs two
   stateless referee gates on `+5%` context growth, after
   `referee_interval_seconds` with new tool calls, or on a held `status 0`
   continuation. The referee sees only the current leg's trace slice and settled
   verdicts (`$USD` amounts redacted), logs `referee_check`, and triggers a
   `"referee"` reset when both gates return `"RESET"` with `plateau_score >=
   plateau_threshold`.
3. **Clean `work/` seeding**: On `"single-direction"` runs with `relay`,
   `<run>/record/` stays on the host and is omitted from `"bwrap"` agent
   sandboxes and `task.md` (`frontier/` and `catalog/` remain mounted read-only
   unless `"isolated": true`). Every `leg_reset` freezes epoch-priced spend,
   deletes `agents/<n>/`, increments `leg`, and seeds `work/` strictly from
   verified baton files: winning `record/` files on `single-direction` (current
   measure noted in `task.md`), a `pareto-frontier` entry selected by descending
   NSGA-II crowding distance, an empty `work/` on `catalog`, or
   `<package>/record/` under `"isolated": true`. With `stretch_targets`, a
   stateless host call computes a numeric target across rotated `tight` /
   `medium` / `bold` tiers (falling back deterministically to `2%` / `5%` / `9%`
   with all prose discarded). Referee and stretch calls count toward
   `budget_dollars` and report as `referee_spend`.

## Run Directory Layout

| Path in `<run>/` | Contents |
|---|---|
| `config.json` | Active run configuration (hidden from `"bwrap"` sandboxes). |
| `control.sock` | Host Unix socket for live `status`, `stop`, `extend`, `modify`, and `replace` (hidden from `"bwrap"` sandboxes). |
| `journal.jsonl` | Append-only supervisor event log (`start`, `end`, `agent_start`, `submission`, `result`, `record`, `frontier`, `catalog`, `leg_reset`, `run_extended`, `agent_modified`, `agent_replaced`, `agent_quiesced`). |
| `bin/` | Helper command symlinks (`submit`, `retract`, `results`) mounted read-only and placed first on every worker's `PATH`. |
| `traces/<n>.jsonl` | Append-only streaming turn and tool-call trace across legs for slot `<n>`. |
| `agents/<n>/` | Current leg's session (`config.json`, `prompt.md`, `task.md`, `journal.jsonl`, `transcript.json`, `inbox/`, `work/`). |
| `submit/<n>/` | Per-worker spool directory for `submit`, `retract`, and `results` requests (mounted read-write only in slot `<n>`). |
| `submit-work/` | Host-only staging workspace where spooled requests are moved and verified out of worker reach (hidden from `"bwrap"` sandboxes). |
| `results/<author>/<id>/` | Immutable copy of submission `<id>`'s files, paired with judgment metadata at `results/<author>/<id>.json` (`<author>` is `"package"` for `result 0` from `<package>/record/`, or `"1".."<agents>"` for worker submissions). |
| `record/` \| `frontier/` \| `catalog/` | Active objective baton directory matching `judge.json`. |
| `parts/<part>/` | Sanitized snapshot of `config.json` (with `auth_file` and `auth_base` stripped) and `package` metadata for each `run`, `continue`, or `drain` part. |

## CLI Subcommand Reference

```sh
# Credential accounts
smenos auth login <openai|anthropic|openrouter> [--account <name>] \
  [--chatgpt --client-id <id> [--auth-base <url>]]
smenos auth list
smenos auth remove <account>

# Scaffolding
smenos init-package <dir> [--objective single-direction|pareto-frontier|catalog]
smenos init <run> --package <dir> \
  [--provider <openai-responses|anthropic|openrouter>] [--model <model>] \
  [--account <name>] [--agents <n>] [--minutes <min>] \
  [--budget-dollars <usd>] [--prices <in,cached,out>]

# Run lifecycle
smenos run <run>
smenos status <run> [--json]
smenos stop <run>
smenos continue <run>
smenos drain <run> [--max-submissions <n>]

# Live steering over <run>/control.sock
smenos extend <run> [--add-minutes <min>] [--budget-dollars <usd>] \
  [--judge-concurrency <n>]
smenos modify <run> <agent> [--brief <file> | --no-brief] [--role <name>] \
  [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] \
  [--message <text>] [--restart]
smenos replace <run> <agent> [--brief <file> | --no-brief] [--role <name>] \
  [--account <name>] [--model <model>] [--reasoning-effort <effort>] \
  [--prices <in,cached,out>] [--message <text>]

# Standalone single-agent harness
smenos agent run <session>
```

- **`smenos init <run> --package <dir>`**: Scaffolds `<run>/config.json`
  (defaulting `--provider` to `"openai-responses"` with `"gpt-5"`, `--agents 4`,
  `--minutes 30`, and `--budget-dollars 25`).
- **`smenos run <run>`**: Runs in the foreground until a terminal condition is
  reached and prints `smenos: the run ended: <reason>` (`time`, `budget`,
  `usage_limit`, `judge_usage_limit`, `interrupted`, `agents_ended`, or
  `agents_finished`).
- **`smenos status <run> [--json]`**: Summarizes run state (`running`, `ended`,
  or `crashed`), elapsed/remaining time, worker spend, `referee_spend`,
  `judge_spend`, baton state and last movement, per-slot leg/restart counts, and
  judgment counts; `--json` emits machine-readable JSON for external coding
  agents and automation.
- **`smenos stop <run>`**: Requests a graceful shutdown over
  `<run>/control.sock` (equivalent to sending `SIGINT` or `SIGTERM` to `smenos
  run`). Never kill the child supervisor process directly: doing so skips the
  `end` event (`status` reports `crashed`) and leaves `"sandbox": "none"`
  children running.
- **`smenos extend <run>`**: Raises the current part's deadline
  (`--add-minutes`), raises `budget_dollars`, or adjusts `judge_concurrency`
  live (`run_extended`). Shortening time, lowering `budget_dollars`, or setting
  `--judge-concurrency > 1` when `"mount_results": true` lacks `recheck` is
  refused. `--judge-concurrency` also works during post-deadline draining and
  `smenos drain`. Update `config.json` on disk before a later `smenos continue`.
- **`smenos modify <run> <agent>`**: Keeps slot `<agent>`'s `work/`, session,
  and transcript in place, updates `task.md` (`--brief <file>` or `--no-brief`)
  and session config, delivers `--message` to `$SMENOS_SESSION/inbox`, and
  restarts only that process when `--restart`, `--model`, `--reasoning-effort`,
  or `--prices` requires it.
- **`smenos replace <run> <agent>`**: Stops slot `<agent>` (or prepares a
  stopped slot), freezes its epoch-priced spend, deletes `agents/<agent>/` while
  preserving `traces/<agent>.jsonl` and `results/`, increments `leg`
  (`agent_replaced`), and launches a clean session with any supplied `--brief`,
  `--no-brief`, `--role`, `--account`, `--model`, `--reasoning-effort`,
  `--prices`, or `--message`.
- **`smenos continue <run>`**: Resumes an `ended` or `crashed` run in the same
  directory, preserving `results/`, baton files, spend history, and surviving
  sessions. Before continuing, `config.json` may update `minutes` (for the new
  part), raise `budget_dollars` (cumulative), or grow `agents`; `sandbox` and
  `isolated` must match the initial run, and surviving slots must keep their
  role name and `provider` unless reset first with `smenos replace`.
- **`smenos drain <run> [--max-submissions <n>]`**: Judges pending queued
  submissions on a stopped run (such as after `judge_usage_limit` or an
  interrupted supervisor) using `judge_proxy` and `judge_concurrency` without
  starting workers, ending with `drained`, `drain_limit`, `judge_usage_limit`,
  or `interrupted`.
- **`smenos agent run <session>`**: Runs one standalone `bash`-only worker loop
  without the swarm supervisor. Populate `<session>/` with `prompt.md`,
  `task.md`, and `config.json` (agent session keys plus `workdir` and either
  `auth_file` or `proxy_socket`) and stream trace lines from standard output.
