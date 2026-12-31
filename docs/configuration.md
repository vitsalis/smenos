# Configuration and CLI Reference

`smenos` ships as a single executable (`smenos`) containing both the host swarm
supervisor and the standalone `bash`-only worker loop (`smenos agent run`).
This document specifies `<run>/config.json`, named credential accounts, role
and model bindings, host-metered judge and referee models, and all CLI
subcommands.

## Minimal and Progressive `config.json`

Everything intrinsic to the problem lives in `<package>/manifest.json` (see
[packages.md](packages.md)); `<run>/config.json` binds execution models,
accounts, time, and dollar budgets. A minimal `<run>/config.json` requires six
keys (`smenos init` scaffolds seven keys including `provider`):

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
paths, `~/` home-relative paths, and relative paths resolved against `<run>/`.
Validate any package or run configuration before starting with
`smenos check <package-or-run> [--json]`.

### Top-Level `config.json` Keys

| Key | Default | Meaning |
|---|---|---|
| `package` | required | Path to the [package](packages.md) directory containing `manifest.json` and `brief.md` (relative paths resolve against `<run>/`). |
| `agents` | required | Positive integer (`>= 1`) assigning slots round-robin across `manifest.json` `roles`, or a non-empty array of slot specs (see [Agent Specifications](#agent-specifications)). |
| `provider` | `"openai-responses"` | Default model adapter: `"openai-responses"`, `"anthropic"`, or `"openrouter"`. Overridable per agent or model spec. |
| `model` | required if `agents` is an integer | Default worker model identifier; non-empty. Optional at top level when every entry in an `agents` array provides `model`. |
| `minutes` | required | Part duration in minutes (`> 0`; fractions allowed). |
| `budget_dollars` | required | Cumulative worker + referee spend cap in USD (`> 0`). |
| `prices` | required if `agents` is an integer | `{ "input", "cached_input", "output", "cache_write"? }` in USD per million tokens (`>= 0`). `cache_write` defaults to `1.25 * prices.input` on `"anthropic"`. |
| `account` | from `provider` | Named credential account (`"openai"`, `"anthropic"`, or `"openrouter"` by default) resolved under `~/.config/smenos/accounts/<account>/auth.json`. |
| `judge_model` | none | Model string (inheriting top-level provider/account/prices) or object `{ "provider"?, "account"?, "model", "prices"?, "reasoning_effort"?, "api_base"?, "max_output_tokens"?, "timeout_seconds"? }` exposed to `judge.command` via `$SMENOS_PROXY_SOCKET`, `$SMENOS_JUDGE_MODEL`, and `$SMENOS_JUDGE_PROVIDER`. Requires `judge_budget_dollars`. |
| `judge_budget_dollars` | none | Host-metered cumulative judge LLM spend cap in USD (`> 0`), required whenever `judge_model` is set (and refused otherwise). Exceeding it ends the run with `judge_budget`. |
| `referee_model` | none | Optional model string or object exposed to an isolated (`"bwrap"` or `"seatbelt"`) `referee.command` via `$SMENOS_PROXY_SOCKET`, `$SMENOS_REFEREE_MODEL`, `$SMENOS_REFEREE_PROVIDER`, and optional `$SMENOS_REFEREE_MAX_OUTPUT_TOKENS` (charged to `budget_dollars`; concurrent in-flight worker and `"slot"` referee proxy calls follow soft-cap semantics where already-dispatched calls may finish before the cap trips). Refused when the effective referee is `"relay"` or `sandbox: "none"`. |
| `leg_dollars` | none | Default per-leg worker spend cap in USD (`> 0`; overridable per `agents` entry). Reaching `85%` sends an inbox wrap-up warning; reaching `100%` resets the leg (`leg_budget`). Must satisfy `budget_dollars / agents >= leg_dollars` (`smenos check` warns below `1.5 * leg_dollars`). |
| `min_leg_fraction` | none | Optional per-leg persistence floor in `[0.01, 0.85]` (overridable per `agents` entry). Below this fraction of `context_window_tokens` (and `leg_dollars` when set), an idle `exit 0` turn keeps `work/` intact and prompts the worker to continue on the same leg (falling back to wrap-up after `2` consecutive `0`-tool-call replies); across leg resets it carries slot-local `LEG_SUMMARY.md` (up to `32 KiB`, sending an inbox limit notice when exceeded) and writes slot-local `PRIOR_LEGS.md` into `work/`. |
| `stall_dollars` | none | Optional run-level spend window in USD (`> 0`, at least `agents * max(leg_dollars)`). When `worker + referee` spend since the last baton advance reaches `stall_dollars` with no unsettled submissions, the run ends with `stalled`. |
| `baton` | from `manifest.json` role | Optional run-wide baton visibility override: `"blind"`, `"observe"`, or `"seed"` (`"seed"` is refused on `catalog`; `"blind"` is refused on `single-direction`). Overridable per `agents` entry. |
| `referee` | from `manifest.json` | Optional run-level referee override: `"relay"` or `{"command": "...", "scope"?: "slot" \| "swarm", "every_seconds"?: 60, "check_every_turns"?: <n>, "sandbox"?: "os" \| "bwrap" \| "seatbelt" \| "none", "time_limit_seconds"?: 60, "memory_bytes"?: 536870912}`. |
| `sandbox` | `"os"` (`"bwrap"` on Linux, `"seatbelt"` on macOS) | `"os"` selects the host OS sandbox (`"bwrap"` on Linux, `"seatbelt"` on macOS; explicit cross-OS values fail closed); `"none"` runs workers with host user access while routing model calls through the host proxy (see [security.md](security.md)). |
| `allow_host_network` | `false` | When `true` under `"bwrap"` or `"seatbelt"`, permits outbound IP and DNS for workers while keeping credentials on the host and judges offline. Refused with `"sandbox": "none"`. |
| `reasoning_effort` | `"high"` | Default reasoning effort requested by workers; overridable per agent entry. |
| `api_base` | from `provider` | Model API base URL (`https://...`, or loopback `http://127.0.0.1` / `localhost` / `[::1]`). |
| `max_output_tokens` | `128000` on allowlisted `"anthropic"` (`claude-opus-4-6*`, `claude-opus-4-7*`, `claude-opus-5*`, `claude-fable-5*`, `claude-sonnet-5*`), `64000` on other `"anthropic"` models (including `claude-sonnet-4-6*` and unknown IDs), unset otherwise | Positive output-token cap; overridable per agent entry. |
| `max_submission_bytes` | `67108864` (`64 MiB`) | Maximum total bytes across all files in one submission (`>= 1`). |
| `max_submission_files` | `64` | Maximum number of files in one submission (`>= 1`). |
| `agent_memory_bytes` | none | Per-agent memory cap in bytes (`> 0`), enforced synchronously via `systemd-run --user --scope` (`MemoryMax`, `MemorySwapMax=0`) on Linux and via sampled physical `footprint` monitoring on macOS, validated against `manifest.json` `requires.memory_bytes`. |
| `agent_cpus` | none | Per-agent CPU quota (`>= 0.01`, e.g. `2.0` -> `CPUQuota=200%`) enforced via `systemd-run --user --scope` on Linux (rejected on native macOS), validated against `requires.cpus` and host CPU count. |
| `bash_timeout_seconds` | `120` | Default `bash -c` command timeout in seconds (`> 0`); per-call cap is `max(bash_timeout_seconds, 300)`. |
| `context_window_tokens` | per `provider` (`960000` on allowlisted `"anthropic"` `claude-opus-4-6*`/`4-7*`/`5*`, `claude-fable-5*`, `claude-sonnet-5*`, and `claude-sonnet-4-6*`; `200000` on other/unknown `"anthropic"` IDs; `272000` `"openai-responses"`; `128000` `"openrouter"`) | Positive context token cap, validated against `requires.context_tokens`. Reaching `85%` sends a wrap-up warning; reaching `100%` triggers a clean `context_window` leg reset. |

## Agent Specifications

`agents` accepts either a positive integer (`"agents": 4`) or a non-empty array
binding slots to package `roles`, model families, accounts, baton modes, and
per-leg dollar caps:

```jsonc
{
  "package": "../../my-problem",
  "minutes": 120,
  "budget_dollars": 80,
  "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 },
  "agents": [
    {
      "name": "opus-builder", "role": "builder", "count": 2,
      "provider": "anthropic", "model": "claude-opus-4-6", "leg_dollars": 10.0
    },
    {
      "name": "gpt-prover", "role": "prover", "baton": "observe",
      "provider": "openai-responses", "model": "gpt-5.4", "leg_dollars": 4.0,
      "prices": { "input": 2.5, "cached_input": 0.25, "output": 15.0 }
    }
  ],
  "judge_model": {
    "provider": "anthropic",
    "model": "claude-opus-4-6"
  },
  "judge_budget_dollars": 15.0,
  "stall_dollars": 40.0
}
```

Each entry in an `agents` array supports `name`, `role` (must match a role
declared in `manifest.json`), `baton` (`"blind"`, `"observe"`, or `"seed"`),
`leg_dollars`, `min_leg_fraction`, `count` (defaults to `1`), `brief`,
`provider`, `account`, `model`, `prices`, `reasoning_effort`, `api_base`,
`max_output_tokens`, and `allow_host_network`.

## Named Credential Accounts and Providers

`smenos auth` stores named credentials under `$SMENOS_CONFIG_DIR/accounts/`,
`$XDG_CONFIG_HOME/smenos/accounts/`, or `~/.config/smenos/accounts/`: each
account lives in its own `0700` directory as a `0600` `auth.json` file. On the
CLI, `smenos auth login`, `smenos init --provider`, `smenos replace --provider`,
and `smenos test-judge --model` accept `"openai"` as a shorthand for
`"openai-responses"`.

| Provider (`provider`) | Default `account` | Default `api_base` + path | Credential formats & behavior |
|---|---|---|---|
| `"openai-responses"` | `"openai"` | `https://api.openai.com/v1/responses` | Static API key (`{"api_key": "sk-..."}`) or ChatGPT OAuth (`{"access_token", "refresh_token", "client_id", "expires_at"}`). Refreshes expiring OAuth tokens under `auth.json.lock`. |
| `"anthropic"` | `"anthropic"` | `https://api.anthropic.com/v1/messages` | Static key (`{"api_key": "sk-ant-..."}`). Sends `x-api-key`, defaults `max_output_tokens` to `128000` on allowlisted 128k models (`64000` on `claude-sonnet-4-6*` and all other/unknown IDs), and maps `reasoning_effort` to adaptive thinking. |
| `"openrouter"` | `"openrouter"` | `https://openrouter.ai/api/v1/chat/completions` | Static key (`{"api_key": "sk-or-v1-..."}`). Sends `Authorization: Bearer`, `stream_options.include_usage`, and `reasoning.effort`. |

When an agent hits a provider quota or subscription usage limit, the supervisor
quiesces only slots sharing that `(provider, account)` credential
(`agent_quiesced`); remaining accounts keep running, and the run ends with
`usage_limit` only if no active workers remain.

## Run Directory Layout

| Path in `<run>/` | Contents |
|---|---|
| `config.json` | Active run configuration, updated atomically on live steering (hidden from `"bwrap"` sandboxes). |
| `control.sock` | Host Unix socket for live `stop`, `extend`, `modify`, and `replace` (hidden from `"bwrap"` sandboxes). |
| `journal.jsonl` | Append-only supervisor event log (`start`, `end`, `agent_start`, `agent_exit`, `agent_finished`, `agent_waiting_cap`, `agent_journal_rejected`, `submission`, `result`, `record`, `record_none`, `frontier`, `catalog`, `withdrawn`, `retracted`, `leg_reset`, `referee_check`, `run_extended`, `agent_modified`, `agent_replaced`, `agent_quiesced`). |
| `bin/` | Helper command symlinks (`submit`, `results`) mounted read-only first on every worker's `PATH`. |
| `proxy-usage/` | Host-metered cumulative token counts per worker slot (`proxy-usage/<n>.json`), judge (`proxy-usage/judge.json`), and referee (`proxy-usage/referee.json`), authoritative for `budget_dollars`, `leg_dollars`, `context_window_tokens`, and `judge_budget_dollars`. |
| `traces/<n>.jsonl` | Append-only streaming turn and tool-call trace across legs for slot `<n>`. |
| `agents/<n>/` | Current leg's session (`config.json`, `prompt.md`, `task.md`, `journal.jsonl`, `transcript.json`, `inbox/`, `work/`). |
| `leg-archives/<n>/<leg>/` | Best-effort host-only snapshot of up to `64` regular non-symlink files from `agents/<n>/work/` (up to `2 MiB` per leg, prioritizing `.md`, `.json`, `.py`, `.rs`, `.txt`) preserved before each `leg_reset`. |
| `referee-state/` | Persistent writable state mounted at `/referee-state` (`$SMENOS_REFEREE_STATE`) for custom executable referees (`referee-state/slot-<n>/` or `referee-state/swarm/`; hidden from workers and judges). |
| `agent-overlay/<n>/` | Kernel `overlayfs` workdirs backing `bwrap --overlay` mounts over `<package>/workspace/`. |
| `submit/<n>/` | Per-worker spool directory for `submit` and `results` requests (mounted read-write only in slot `<n>`). |
| `submit-work/` | Host-only staging workspace where spooled requests are moved and verified out of worker reach. |
| `results/<author>/<id>/` | Immutable copy of submission `<id>`'s files, paired with judgment metadata at `results/<author>/<id>.json` (`<author>` is `"package"` for `result 0` from `<package>/baseline/`, or `"1".."<agents>"`). |
| `record/` \| `frontier/` \| `catalog/` | Active objective baton directory (mounted live read-only at `/baton` for `"observe"` slots and snapshotted per leg at `<run>/leg-baton/<n>/` for `"seed"` slots; `"blind"` `catalog` slots on leg `>= 2` mount only `/baton/self_settled.json`). |

## CLI Subcommand Reference

```sh
# Credential accounts
smenos auth login <openai|openai-responses|anthropic|openrouter> [--account <name>] \
  [--chatgpt --client-id <id> [--auth-base <url>]]
smenos auth list
smenos auth remove <account>

# Scaffolding, static validation, and local judge verification
smenos init-package <dir> [--objective <single-direction|pareto-frontier|catalog>] \
  [--referee <relay|plateau>]
smenos init <run> --package <dir> \
  [--provider <openai|openai-responses|anthropic|openrouter>] [--model <model>] \
  [--account <name>] [--agents <n>] [--minutes <min>] \
  [--budget-dollars <usd>] [--prices <in,cached,out>]
smenos check <package-or-run> [--json]
smenos test-judge <package> [<submission-dir>] \
  [--model <provider>:<model>[:<account>]] [--api-base <url>] \
  [--baton <dir>] [--role <role>] [--expect <valid|invalid>] [--json]

# Run lifecycle and inspection
smenos run <run>
smenos status <run> [--json]
smenos results <run> [--valid | --invalid | --id <n>] [--json]
smenos stop <run>
smenos continue <run>
smenos drain <run> [--max-submissions <n>]

# Steering (live over <run>/control.sock; replace also supports stopped runs)
smenos extend <run> [--add-minutes <minutes>] [--budget-dollars <dollars>] \
  [--judge-budget-dollars <dollars>] [--leg-dollars <dollars>] \
  [--stall-dollars <dollars>]
smenos modify <run> <agent> [--name <name>] [--brief <file> | --no-brief] \
  [--model <model>] [--reasoning-effort <effort>] [--prices <in,cached,out>] \
  [--message <text>] [--restart]
smenos replace <run> <agent> [--name <name>] [--brief <file> | --no-brief] \
  [--provider <openai|openai-responses|anthropic|openrouter>] [--model <model>] \
  [--reasoning-effort <effort>] [--prices <in,cached,out>] [--account <name>] \
  [--message <text>]

# Standalone single-agent harness and metadata
smenos agent run <session>
smenos --help | -h
smenos --version | -V
```

- **`smenos check <package-or-run> [--json]`**: Validates
  `<package>/manifest.json` (or `<run>/config.json` against its referenced
  package), rejecting schema errors, invalid role bindings, `catalog` +
  `"seed"` and `single-direction` + `"blind"`, `requires` CPU / memory /
  context violations against explicit caps, `leg_dollars` vs `budget_dollars`
  and `stall_dollars` arithmetic, `/tmp` or nested run paths under `"bwrap"`,
  and escaping symlinks or cross-tree hardlinks, while emitting readiness
  warnings when `bwrap`, `systemd-run`, host memory/CPU capacity, or account
  `auth.json` files are missing or `"sandbox": "none"` is configured.
- **`smenos init <run> --package <dir>`**: Scaffolds a 7-key `<run>/config.json`
  (defaulting `--agents 4`, `--minutes 30`, `--budget-dollars 25`, and
  `--provider` to `"openai-responses"`).
- **`smenos run <run>`**: Runs in the foreground until a terminal condition is
  reached and prints `smenos: the run ended: <reason>` (`time`, `budget`,
  `judge_budget`, `stalled`, `usage_limit`, `judge_usage_limit`, `interrupted`,
  `agents_ended`, or `agents_finished`).
- **`smenos status <run> [--json]`**: Reads run files directly and summarizes
  run state, timing, worker spend, `referee_spend`, host-metered `judge_spend`,
  active baton entries and last movement, per-slot leg/restart counts, and
  judgment counts (`valid`, `invalid`, `judge_fault`, `withdrawn`, `retracted`).
- **`smenos results <run> [--valid | --invalid | --id <n>] [--json]`**: Lists
  settled and pending submissions across `"package"` and worker slots, with
  full verdict details, `code` / `fault`, `feedback`, `summary`, and files
  under `--id <n>`.
- **`smenos stop <run>`**: Requests a graceful shutdown over
  `<run>/control.sock`, stopping workers and draining queued judgments.
- **`smenos extend <run>`**: Raises the current part's deadline
  (`--add-minutes`), `budget_dollars`, `judge_budget_dollars`, default
  `leg_dollars`, or `stall_dollars` live (`run_extended`), persisting config
  updates atomically to `<run>/config.json`.
- **`smenos modify <run> <agent>`** and **`smenos replace <run> <agent>`**:
  Steer an individual slot in place (`agent_modified`) or retire and relaunch a
  clean leg (`agent_replaced`). Passing `--brief <file>` or `--no-brief`
  persists the slot's brief update to `<run>/config.json` (for subsequent leg
  resets and `smenos continue`) and delivers the updated task instructions
  inline through the slot's inbox without requiring the worker to inspect
  `$SMENOS_SESSION/task.md`.
- **`smenos continue <run>`** and
  **`smenos drain <run> [--max-submissions <n>]`**: Resume a stopped run in
  place or settle remaining queued submissions without starting workers
  (`drained`, `drain_limit`, `judge_usage_limit`, `judge_budget`, or
  `interrupted`).
- **`smenos test-judge <package> [<submission-dir>]`**: Evaluates
  `<submission-dir>` (or `<package>/baseline/` when omitted) inside the
  package's configured judge sandbox with optional `--model
  <provider>:<model>[:<account>]`, `--api-base <url>`, `--baton <dir>`, `--role
  <role>`, `--expect <valid|invalid>`, and `--json`.
- **`smenos agent run <session>`**, **`smenos --help | -h`**, and
  **`smenos --version | -V`**: Run one standalone `bash`-only session or print
  CLI usage and version metadata.
