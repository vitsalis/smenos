# Configuration and CLI Reference

`smenos` ships as a single executable (`smenos`) containing both the host swarm
supervisor and the standalone `bash`-only worker loop (`smenos agent run`). This
document specifies `<run>/config.json`, named credential accounts, `agents`,
`judge_proxy`, `relay`, and all CLI subcommands.

## Minimal and Progressive `config.json`

A minimal `<run>/config.json` requires seven keys (`provider` is optional and
defaults to `"openai-responses"`):

```json
{
  "package": "../../my-problem",
  "agents": 4,
  "provider": "anthropic",
  "model": "claude-opus-4-6",
  "minutes": 30,
  "budget_dollars": 25,
  "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 }
}
```

Path fields in `config.json` (`package` and `agents[*].brief`) accept absolute
paths, `~/` home-relative paths, and relative paths resolved against `<run>/`
(for example, `"../../my-problem"` from `./runs/run-1/config.json`). Any unknown
key, invalid value, failed host preflight check, or malformed package refuses
the run before any agent starts.

### Top-Level `config.json` Keys

| Key | Default | Meaning |
|---|---|---|
| `package` | required | Path to the [problem package](packages.md) directory (relative paths resolve against `<run>/`). |
| `agents` | required | Positive integer (`>= 1`) for a homogeneous swarm, or a non-empty array of per-slot agent specs (see [Agent Specifications](#agent-specifications)). |
| `provider` | `"openai-responses"` | Default model adapter: `"openai-responses"`, `"anthropic"`, or `"openrouter"`. Overridable per agent entry. |
| `model` | required if `agents` is an integer | Default model identifier called by workers; non-empty. Optional at top level when every entry in an `agents` array provides `model`. |
| `minutes` | required | Part duration in minutes (`> 0`; fractions allowed). |
| `budget_dollars` | required | Cumulative worker + referee spend cap in USD (`> 0`). Zero-priced subscription slots (`prices` all `0`) do not count toward `budget_dollars`. |
| `prices` | required if `agents` is an integer | `{ "input", "cached_input", "output" }` in USD per million tokens (`>= 0`). Optional at top level when every entry in an `agents` array provides `prices`. |
| `account` | from `provider` | Named credential account (`"openai"`, `"anthropic"`, or `"openrouter"` by default) resolved under `~/.config/smenos/accounts/<account>/auth.json`. Overridable per agent entry. |
| `sandbox` | `"bwrap"` | `"bwrap"` confines filesystem, PIDs, and network (by default) and proxies credentials on the host; `"none"` runs workers with host user access (see [security.md](security.md)). |
| `allow_host_network` | `false` | When `true` under `"sandbox": "bwrap"`, omits `--unshare-net` for workers (overridable per agent entry) while keeping credentials on the host and judges `--unshare-net`. Refused with `"sandbox": "none"`. |
| `reasoning_effort` | `"high"` | Default reasoning effort requested by workers; non-empty. Overridable per agent entry. |
| `api_base` | from `provider` | Model API base URL (`https://api.openai.com/v1`, `https://api.anthropic.com/v1`, or `https://openrouter.ai/api/v1`). Overridable per agent entry. |
| `max_output_tokens` | `32768` on `"anthropic"`, unset otherwise | Positive output-token cap. Defaults to `32768` for `"anthropic"`; optional on `"openai-responses"` and `"openrouter"`. Overridable per agent entry. |
| `judge_concurrency` | `1` | Parallel `command` judgment limit (`>= 1`). Values above `1` require `recheck` in `judge.json` whenever `judge.json` sets `"mount_results": true`. |
| `isolated` | `false` | When `true`, omits the read-only objective baton directory (`record/`, `frontier/`, or `catalog/`) from `"bwrap"` agent sandboxes and `task.md` while maintaining the baton on the host. |
| `agent_memory_bytes` | none | Per-agent memory limit in bytes (`> 0`) enforced via `systemd-run --user --scope` (`MemoryMax`, `MemorySwapMax=0`). |
| `judge_proxy` | none | Non-empty map of host-authenticated model proxy sockets mounted into `"bwrap"` judge `command` and `recheck` stages (see [Judge Proxy Endpoints](#judge-proxy-endpoints)). |
| `relay` | none | Clean-artifact leg loop and stateless host Two-Gate Referee settings (see [Relay Loop and Two-Gate Referee](#relay-loop-and-two-gate-referee)). |

### Agent Session Keys and Built-In Runtime Defaults

Top-level `config.json` exposes two session-tuning keys and writes them into
each slot's `agents/<n>/config.json` alongside resolved provider settings and
built-in runtime limits:

| Key | Default | Meaning |
|---|---|---|
| `bash_timeout_seconds` | `120` | Default `bash -lc` command timeout in seconds (`> 0`) when the model omits `timeout_seconds`. The per-call maximum is `max(bash_timeout_seconds, 300)`. |
| `context_window_tokens` | per `provider` (`200000` `"anthropic"`, `272000` `"openai-responses"`, `128000` `"openrouter"`) | Positive context token cap. Without `relay`, exceeding it resets the transcript from `task.md` while keeping `work/`. With `relay`, exceeding it triggers a clean leg reset. |

The supervisor and worker loop internalize standard operational defaults rather
than exposing them in `config.json`:

- Workers always use the built-in ~200-word mechanics prompt
  (`crates/agent/prompt.md`) layered with `<package>/problem.md` and any
  per-slot `brief`.
- Failed processes restart up to `3` times within a `60`-minute sliding window
  (fresh-transcript API rejections and fatal errors stop immediately).
- Agents exiting `status 0` continue while at least `2` minutes remain, with
  `10`-second exponential backoff (up to 32x) on rapid or zero-tool exits and
  failure restarts. Inbox arrival wakes a waiting continuation immediately.
- Agent sessions cap inline bash output at `40000` bytes, model calls at `900`
  seconds, transient API retries at `3` (`10`-second wait), and API refusal
  recoveries at `3`.

## Agent Specifications

`agents` accepts either a positive integer (`"agents": 4`, requiring top-level
`model` and `prices`) or a non-empty array of slot specifications:

```jsonc
{
  "package": "../../my-problem",
  "minutes": 120,
  "budget_dollars": 80,
  "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 },
  "agents": [
    { "name": "opus-general", "provider": "anthropic", "model": "claude-opus-5-5", "count": 2 },
    {
      "name": "opus-focus-a", "provider": "anthropic",
      "model": "claude-opus-5-5", "account": "anthropic-2",
      "brief": "../../focus/lens-a.md"
    },
    {
      "name": "astra-focus-b", "provider": "openai-responses",
      "model": "gpt-6.3-astra", "brief": "../../focus/lens-b.md",
      "prices": { "input": 8.0, "cached_input": 0.4, "output": 40.0 }
    }
  ]
}
```

Each entry in an `agents` array supports:

- `name`: Optional label (non-empty, not `"-"`, no whitespace or control
  characters).
- `count`: Optional positive integer (`>= 1`, defaults to `1`).
- `brief`: Optional regular UTF-8 file (non-blank, not a symlink, outside the
  accounts directory) appended to `task.md` under `## Brief`.
- Optional per-entry overrides: `provider`, `account`, `model`, `prices`,
  `reasoning_effort`, `api_base`, `max_output_tokens`, and
  `allow_host_network`.
- When an entry switches `provider` away from the top-level `provider`, `model`
  is required on that entry; `api_base`, `account`, `"anthropic"`
  `max_output_tokens` (`32768`), and `context_window_tokens` (unless overridden
  at top level) default from the entry's `provider` instead of inheriting the
  top-level provider's defaults.

## Named Credential Accounts and Providers

`smenos auth` stores named credentials under `$SMENOS_CONFIG_DIR/accounts/`,
`$XDG_CONFIG_HOME/smenos/accounts/`, or `~/.config/smenos/accounts/`: each
account lives in its own `0700` directory as a `0600` `auth.json` file. Run
configurations reference credentials exclusively by `account` name.

| Provider (`provider`) | Default `account` | Default `api_base` + path | Credential formats & behavior |
|---|---|---|---|
| `"openai-responses"` | `"openai"` | `https://api.openai.com/v1/responses` | Accepts either a static OpenAI API key (`{"api_key": "sk-..."}`, optional `expires_at`) via `smenos auth login openai` or ChatGPT OAuth (`{"access_token", "refresh_token", "client_id", "expires_at"}`, optional `auth_base`) via `smenos auth login openai --chatgpt --client-id <id> [--auth-base <url>]`. Non-default `--auth-base` is stored inside `auth.json`. Sends `Authorization: Bearer <token>`, `reasoning.effort`, and encrypted reasoning items. OAuth tokens within 5 minutes of `expires_at` lock `auth.json.lock`, refresh at `<auth_base>/api/accounts/oauth/token`, and atomically rewrite `auth.json` (`0600`). |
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
the supervisor quiesces only slots sharing that canonical `(provider, account)`
credential (`agent_quiesced`); slots bound to other accounts continue running,
and the run ends with `usage_limit` only if no active workers remain. Assigning
`judge_proxy` its own account prevents worker bursts from starving LLM-backed
judges.

## Judge Proxy Endpoints

`judge_proxy` maps endpoint names (`1..=64` characters matching
`[a-z0-9][a-z0-9_-]*`, with distinct uppercased `SMENOS_PROXY_SOCKET_<NAME>`
names) to host-authenticated upstream endpoints mounted read-only at
`/run/smenos-proxy/<name>.sock` inside `"bwrap"` judge `command` and `recheck`
stages (never inside `preflight` or workers):

| Field of `judge_proxy.<name>` | Default | Meaning |
|---|---|---|
| `provider` | `"openai-responses"` | `"openai-responses"`, `"anthropic"`, or `"openrouter"`. |
| `account` | from `provider` | Named credential account under `accounts/<account>/auth.json`. |
| `api_base` | from `provider` | Upstream base URL without query or fragment. |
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
| `referee_interval_seconds` | `720` | Wall-clock interval in seconds (`>= 1`) between periodic referee checks when new tool calls have occurred. |

Relay execution enforces three mechanisms:

1. **Hard caps and in-flight settlement**: Reaching 100% of
   `leg_budget_dollars` (`"leg_budget"`) or the slot's `context_window_tokens`
   (`"context_window"`), or exiting a resumed turn with `status 0`, `0` tool
   calls, and no unsettled submission (`"idle_turn"`), resets the leg. When a
   hard cap triggers, the supervisor stops the worker, drains already-staged
   spool entries from `submit/<n>/`, and waits for any unsettled submission
   from that `(agent, leg)` to settle before resetting the leg.
2. **Stateless Two-Gate Referee**: Once a leg has at least `8` tool calls and
   holds no unsettled submission in `preflight`, `command`, or `recheck`, the
   host runs two stateless referee gates (using `"medium"` reasoning effort)
   periodically after `referee_interval_seconds` (when new tool calls have
   occurred) or on a held `status 0` continuation. The referee sees only the
   current leg's trace slice (retaining `submit` and non-zero exit turns plus
   sampled earlier turns and full recent turns, with `$USD` amounts redacted)
   and settled verdicts, logs `referee_check`, and triggers a `"referee"` reset
   when both gates return `"RESET"` with `plateau_score >= 80`. Referee calls
   count toward `budget_dollars` and report as `referee_spend`.
3. **Clean `work/` seeding and consistent baton visibility**: All three
   objectives mount their active baton directory (`record/`, `frontier/`, or
   `catalog/`) read-only into `"bwrap"` agent sandboxes whenever `"isolated"`
   is `false`. Every `leg_reset` freezes epoch-priced spend, deletes
   `agents/<n>/`, increments `leg`, and seeds `work/` strictly from verified
   baton files: winning `record/` files on `single-direction` (current measure
   noted in `task.md`), a `pareto-frontier` entry selected by descending
   NSGA-II crowding distance, an empty `work/` on `catalog`, or
   `<package>/record/` under `"isolated": true`.

## Run Directory Layout

| Path in `<run>/` | Contents |
|---|---|
| `config.json` | Active run configuration, updated atomically on live steering (hidden from `"bwrap"` sandboxes). |
| `control.sock` | Host Unix socket for live `status`, `stop`, `extend`, `modify`, and `replace` (hidden from `"bwrap"` sandboxes). |
| `journal.jsonl` | Append-only supervisor event log (`start`, `end`, `agent_start`, `submission`, `result`, `record`, `frontier`, `catalog`, `leg_reset`, `run_extended`, `agent_modified`, `agent_replaced`, `agent_quiesced`). |
| `bin/` | Helper command symlinks (`submit`, `results`) mounted read-only and placed first on every worker's `PATH`. |
| `traces/<n>.jsonl` | Append-only streaming turn and tool-call trace across legs for slot `<n>`. |
| `agents/<n>/` | Current leg's session (`config.json`, `prompt.md`, `task.md`, `journal.jsonl`, `transcript.json`, `inbox/`, `work/`). |
| `submit/<n>/` | Per-worker spool directory for `submit` and `results` requests (mounted read-write only in slot `<n>`). |
| `submit-work/` | Host-only staging workspace where spooled requests are moved and verified out of worker reach (hidden from `"bwrap"` sandboxes). |
| `results/<author>/<id>/` | Immutable copy of submission `<id>`'s files, paired with judgment metadata at `results/<author>/<id>.json` (`<author>` is `"package"` for `result 0` from `<package>/record/`, or `"1".."<agents>"` for worker submissions). |
| `record/` \| `frontier/` \| `catalog/` | Active objective baton directory matching `judge.json`. |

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

# Live steering over <run>/control.sock (persisted to <run>/config.json)
smenos extend <run> [--add-minutes <min>] [--budget-dollars <usd>] \
  [--judge-concurrency <n>]
smenos modify <run> <agent> [--name <name>] [--brief <file> | --no-brief] \
  [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] \
  [--message <text>] [--restart]
smenos replace <run> <agent> [--name <name>] [--brief <file> | --no-brief] \
  [--provider <openai-responses|anthropic|openrouter>] [--account <name>] \
  [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] \
  [--message <text>]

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
  `<run>/control.sock`, stopping workers and draining queued judgments; running
  `smenos stop <run>` a second time halts new queued judge dispatches so
  remaining submissions can be settled later with `smenos drain <run>`. Sending
  `SIGINT` or `SIGTERM` to `smenos run` exits the foreground CLI immediately
  while the detached supervisor finishes draining in the background. Never kill
  the child supervisor process directly: doing so skips the `end` event
  (`status` reports `crashed`) and leaves `"sandbox": "none"` children running.
- **`smenos extend <run>`**: Raises the current part's deadline
  (`--add-minutes`), raises `budget_dollars`, or adjusts `judge_concurrency`
  live (`run_extended`), atomically persisting `budget_dollars` and
  `judge_concurrency` into `<run>/config.json`. Shortening time, lowering
  `budget_dollars`, or setting `--judge-concurrency > 1` when `"mount_results":
  true` lacks `recheck` is refused. `--judge-concurrency` also works during
  post-deadline draining and `smenos drain`.
- **`smenos modify <run> <agent>`**: Keeps slot `<agent>`'s `work/`, session,
  and transcript in place, updates `task.md` (`--brief <file>` or `--no-brief`,
  supported on any run), `--name`, and session config, atomically persists the
  updated configuration to `<run>/config.json`, delivers `--message` to
  `$SMENOS_SESSION/inbox`, and restarts only that process when `--restart`,
  `--model`, `--reasoning-effort`, or `--prices` requires it.
- **`smenos replace <run> <agent>`**: Stops slot `<agent>` (or prepares a
  stopped slot), freezes its epoch-priced spend, deletes `agents/<agent>/` while
  preserving `traces/<agent>.jsonl` and `results/`, increments `leg`
  (`agent_replaced`), atomically persists the updated configuration to
  `<run>/config.json`, and launches a clean session with any supplied `--name`,
  `--brief`, `--no-brief`, `--provider` (requires `--model` when switching
  providers and updates the host proxy upstream live), `--account`, `--model`,
  `--reasoning-effort`, `--prices`, or `--message`.
- **`smenos continue <run>`**: Resumes an `ended` or `crashed` run in the same
  directory, preserving `results/`, baton files, spend history, surviving
  sessions, and any live steering persisted to `<run>/config.json`. Before
  continuing, `config.json` may update `minutes` (for the new part), raise
  `budget_dollars` (cumulative), or grow `agents`; `sandbox` and `isolated` must
  match the initial run, and surviving slots must keep their name and `provider`
  unless reset first with `smenos replace`.
- **`smenos drain <run> [--max-submissions <n>]`**: Judges pending queued
  submissions on a stopped run (such as after `judge_usage_limit` or an
  interrupted supervisor) using `judge_proxy` and `judge_concurrency` without
  starting workers, ending with `drained`, `drain_limit`, `judge_usage_limit`,
  or `interrupted`.
- **`smenos agent run <session>`**: Runs one standalone `bash`-only worker loop
  without the swarm supervisor. Populate `<session>/` with `prompt.md`,
  `task.md`, and `config.json` (agent session keys plus `workdir` and either
  `auth_file` or `proxy_socket`) and stream trace lines from standard output.
