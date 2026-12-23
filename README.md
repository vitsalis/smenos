# smenos

`smenos` runs a multi-agent research swarm on a single Linux machine. You write
a problem package—a formal problem statement and a program that judges candidate
submissions—and `swarm` supervises a fleet of sandboxed agents working on it in
parallel. Every state transition, transcript, trace, submission, and judgment
lives as plain files in the run directory.

## Overview and FreeHand Lineage

Each `smenos` worker is built on the minimal agent harness philosophy introduced
by Microsoft Research's [FreeHand](https://github.com/microsoft/FreeHand)
(*"Freehand: The Bitter Lesson Comes to Agent Harnesses"*):

- **One tool (`bash`)**: The agent loop (`crates/agent`) exposes a single `bash`
  tool with model-chosen timeouts (`bash -lc`). File editing, search, building
  code, running experiments, and submitting candidate artifacts (`submit`,
  `results`, `retract`) all happen through standard shell commands.
- **Minimal mechanics-only prompt**: The system prompt
  (`crates/agent/prompt.md`) is ~200 words describing only how turns,
  `$AGENT_SESSION/inbox`, truncation, and transcript resets behave—imposing no
  rigid workflow or tool middleware on frontier models.

Around that minimal core, `smenos` adds a Rust swarm supervisor (`crates/swarm`,
built with blocking I/O, zero async runtime, and four pinned crate
dependencies):

- **Streaming model adapters**: Native adapters for ChatGPT
  (`"openai-responses"`), Claude (`"anthropic"`), and OpenRouter
  (`"openrouter"`), combinable across worker `roles` and `judge_proxy` endpoints
  in the same run.
- **OS-native `bubblewrap` sandboxing and host-proxied credentials**: Under
  `"sandbox": "bwrap"`, API keys and OAuth tokens stay on the host behind
  per-agent and per-judge Unix domain sockets; `/package/judge` and
  `/package/judge.json` are masked from agents; network namespaces are isolated
  by default; and memory caps are enforced with `systemd-run --user`.
- **Three objective batons and tiered judging**: Packages optimize a scalar
  measure (`single-direction` -> `record/`), a multi-metric tradeoff set
  (`pareto-frontier` -> `frontier/`), or a deduplicated set of findings
  (`catalog` -> `catalog/`), backed by optional `preflight`, parallel `command`,
  serial `recheck`, and result `withdraws`.
- **Clean-artifact `relay` loop**: Optionally divides each agent's work into
  budget- and context-bounded clean-workspace legs seeded strictly from
  verified baton artifacts and monitored by a stateless host Two-Gate Referee.

```mermaid
flowchart LR
  subgraph Host["Host Supervisor (swarm)"]
    Sup["Supervisor + Referee"]
    Proxy["Auth Reverse Proxy (holds auth_file)"]
    Results["results/ + journal.jsonl"]
    Baton["Objective Baton (record/ | frontier/ | catalog/)"]
  end

  subgraph AgentBox["Agent Sandbox (bwrap --unshare-net)"]
    Agent["agent (bash-only loop)"]
    Work["work/ + .submit/n/"]
    PkgRO["/package (ro, judge masked)"]
  end

  subgraph JudgeBox["Judge Sandbox (bwrap --unshare-net)"]
    Stages["preflight -> command -> recheck"]
  end

   Providers["ChatGPT / Claude / OpenRouter"]

  Agent -->|"Unix socket /run/smenos-proxy.sock"| Proxy
  Stages -.->|"Optional /run/smenos-proxy/name.sock"| Proxy
  Proxy -->|"HTTPS + host-injected auth"| Providers
  Agent --> Work
  PkgRO --> Agent
  Work -->|"staged files"| Stages
  Stages -->|"verdict JSON"| Sup
  Sup --> Results
  Sup --> Baton
  Baton -.->|"read-only mount or relay seed"| Agent
```

## How `smenos` Works

### Model Adapters

Both `agent` and `swarm`'s host reverse proxy speak three streaming HTTP APIs
natively. A run sets a default `provider` at the top level of `config.json`, and
individual `roles` groups or `judge_proxy` endpoints can override it to mix
model families within one swarm:

| Adapter (`provider`) | Upstream endpoint | Credential file (`auth_file`) | Auth header injected | Reasoning & limits |
|---|---|---|---|---|
| **ChatGPT** (`"openai-responses"`, default) | `<api_base>/responses` (`https://api.openai.com/v1`) | OAuth JSON (`access_token`, `refresh_token`, `client_id`, `expires_at`) | `Authorization: Bearer <access_token>` | Sends `reasoning.effort` and encrypted reasoning items; refreshes expiring logins under `<auth_file>.lock` at `<auth_base>/api/accounts/oauth/token`. |
| **Claude** (`"anthropic"`) | `<api_base>/messages` (`https://api.anthropic.com/v1`) | Static JSON (`api_key`, optional `expires_at`) | `x-api-key: <api_key>` | Requires `max_output_tokens`; `"none"`/`"off"` disables thinking, any other `reasoning_effort` enables adaptive thinking (`output_config.effort`). |
| **OpenRouter** (`"openrouter"`) | `<api_base>/chat/completions` (`https://openrouter.ai/api/v1`) | Static JSON (`api_key`, optional `expires_at`) | `Authorization: Bearer <api_key>` | Sends `reasoning.effort` (`"none"` when `"none"`/`"off"`) and `stream_options.include_usage`; omits `max_tokens` unless `max_output_tokens` is set. |

When an agent hits a provider quota or subscription usage limit during a
multi-credential run, `swarm` quiesces only the agents sharing that `auth_file`
while agents on other credentials continue running.

### Setting Up a Swarm

A run combines an immutable **problem package** with a **run directory** holding
`config.json`:

1. **Choose an objective in `judge.json`**:
   - `single-direction`: Optimizes one scalar `measure` (`"higher"` or
     `"lower"`, optional `min_delta`); the winning files and `record.json` live
     in `<run>/record/`.
   - `pareto-frontier`: Optimizes 2+ named `metrics` (optional per-metric
     `epsilon` and `max_entries` NSGA-II crowding-distance thinning); active
     non-dominated entries live in `<run>/frontier/`.
   - `catalog`: Accumulates distinct valid discoveries by canonical `dedup_key`
     (with optional `tags`); active findings live in `<run>/catalog/`.
2. **Configure worker `agents` and optional `roles`**:
   - Run homogeneous workers with top-level `agents`, `provider`, `model`, and
     `reasoning_effort`, or partition slots into `roles` groups that vary
     `provider`, `model`, `reasoning_effort`, `prices`, and optional `brief`
     files across model families.
   - Configure optional `judge_proxy` endpoints when a sandboxed judge calls one
     or more LLMs (for example, cross-family verification before a submission
     updates the baton).
3. **Optionally enable `relay`**:
   - Without `relay`, each agent keeps a continuous workspace and transcript
     (resetting the transcript from `task.md` only if `context_window_tokens` is
     exceeded).
   - With `relay`, each agent works in bounded clean-workspace legs capped by
     `leg_budget_dollars`, `context_window_tokens`, and the host Two-Gate
     Referee, re-seeding `work/` on each leg strictly from verified baton files.

### Sandboxing and Credential Isolation

Setting `"sandbox": "bwrap"` on `config.json` and `judge.json` enforces separate
Linux user, PID, mount, and network namespaces via `bubblewrap`, paired with
`systemd-run --user --scope` memory enforcement (`MemoryMax`,
`MemorySwapMax=0`):

| Boundary | Agent (`"sandbox": "bwrap"`) | Judge `preflight` (`"bwrap"`) | Judge `command` & `recheck` (`"bwrap"`) |
|---|---|---|---|
| **Filesystem mounts** | System dirs (`ro`), `/package` (`ro`, with `judge` and `judge.json` masked), `agents/<n>/` (`rw`), `.submit/<n>/` (`rw`), baton dir (`ro`, unless `isolated` or `single-direction` `relay`). | System dirs (`ro`), `/package` (`ro`, full), staged submission (`ro`), private `/tmp` and `HOME` (`rw`), optional `/results` (`ro`). | System dirs (`ro`), `/package` (`ro`, full), fresh submission copy (`rw`), private `/tmp` and `HOME` (`rw`), optional `/results` (`ro`). |
| **Hidden host files** | `auth_file`, `<run>/config.json`, `<run>/control.sock`, `<run>/results/`, `<run>/parts/`, other agents' directories, host `$HOME`. | `auth_file`, `<run>/config.json`, `<run>/control.sock`, agent sessions, host `$HOME`. | `auth_file`, `<run>/config.json`, `<run>/control.sock`, agent sessions, host `$HOME`. |
| **Network** | `--unshare-net` by default (loopback only; optional `allow_host_network`). | Always `--unshare-net`. | Always `--unshare-net`. |
| **Model credentials** | Host proxy socket `/run/smenos-proxy.sock` bound strictly to that agent's model endpoint; `auth_file` never mounted. | None (`judge_proxy` sockets never mounted). | Optional named host proxy sockets `/run/smenos-proxy/<name>.sock` (`judge_proxy`); `auth_file` never mounted. |

Before starting any agent under `"bwrap"`, `swarm` verifies `/package/judge`
and `/package/judge.json` are neither symlinks nor hardlinked outside `judge/`,
and rejects `auth_file` paths inside `/`, `/tmp`, system directories, `<run>`,
or `<package>`.

## Setup

### Prerequisites

`smenos` runs on Linux.

| Tool | Requirement |
|---|---|
| Rust | `rustup` installs the toolchain pinned in `rust-toolchain.toml`. |
| `bash` | Runs every command of an agent. |
| `sh`, `kill` | Run judge stages and terminate timed-out process groups. |
| `bubblewrap` | `bwrap` on `PATH` with unprivileged user namespaces, for `"sandbox": "bwrap"`. |
| `systemd` | `systemd-run --user` on `PATH`, for `judge.memory_bytes`, `judge.preflight.memory_bytes`, `judge.recheck.memory_bytes`, and `agent_memory_bytes`. |
| `make` | Runs repository checks and CI targets. |

On Ubuntu 24.04 and later, the default AppArmor policy restricts unprivileged
user namespaces for `/usr/bin/bwrap`. Install `bubblewrap` and grant `userns`:

```sh
sudo apt-get update
sudo apt-get install --yes bubblewrap apparmor-profiles
sudo apparmor_parser -r \
  /usr/share/apparmor/extra-profiles/bwrap-userns-restrict
sudo tee /etc/apparmor.d/bwrap <<'EOF'
abi <abi/4.0>,
include <tunables/global>
profile bwrap /usr/bin/bwrap flags=(unconfined) {
  userns,
}
EOF
sudo apparmor_parser -r /etc/apparmor.d/bwrap
```

### Build

```sh
cargo build --release --locked
```

This produces `target/release/agent` and `target/release/swarm`.

### Sign In (Provider Credentials)

Each agent or `judge_proxy` endpoint reads credentials from one JSON file named
by `auth_file`. `smenos` has no built-in login command; create each provider's
file (mode `0600`) inside its own dedicated directory (mode `0700`), such as
`~/.config/smenos/<provider>/auth.json`. Under `"sandbox": "bwrap"`, credential
files remain on the host and are never mounted into any sandbox.

#### ChatGPT (`"provider": "openai-responses"`, default)

Tokens come from OpenAI's "Sign in with ChatGPT" flow for open-source local
apps (<https://developers.openai.com/siwc/token-sharing-open-source>), run with
your app's client ID:

| Key | Content |
|---|---|
| `access_token` | String. Sent as the `Bearer` token of each Responses API call. |
| `refresh_token` | String. Exchanged for a fresh token when `access_token` nears expiry. |
| `client_id` | String. OAuth client ID the login was issued to. |
| `expires_at` | Integer. Unix seconds at which `access_token` expires. |

When `expires_at` is within five minutes, the agent (or the supervisor's host
proxy under `"sandbox": "bwrap"`) locks `<auth_file>.lock`, refreshes the login
at `<auth_base>/api/accounts/oauth/token`, and rewrites `auth_file` atomically
with mode `0600`, preserving extra JSON keys. A refused refresh stops the agent
until you sign in again.

#### Claude (`"provider": "anthropic"`)

Anthropic uses a static API key (`sk-ant-api...`). The file is never refreshed
or rewritten:

| Key | Content |
|---|---|
| `api_key` | Non-empty string. Sent as the `x-api-key` header on each Messages call. |
| `expires_at` | Optional integer Unix seconds. If set and in the past, the agent stops without calling the API. |

```sh
install -d -m 0700 ~/.config/smenos/anthropic
umask 077
printf '{"api_key":"sk-ant-api..."}\n' > ~/.config/smenos/anthropic/auth.json
```

Calls post to `<api_base>/messages`
(`"api_base": "https://api.anthropic.com/v1"`), require `max_output_tokens`,
and map `reasoning_effort` (`"none"` or `"off"` disables thinking; any other
value enables adaptive thinking with `output_config.effort`).

#### OpenRouter (`"provider": "openrouter"`)

OpenRouter uses a static API key (`sk-or-v1-...`). The file is never refreshed
or rewritten:

| Key | Content |
|---|---|
| `api_key` | Non-empty string. Sent as the `Bearer` token on each Chat Completions call. |
| `expires_at` | Optional integer Unix seconds. If set and in the past, the agent stops without calling the API. |

```sh
install -d -m 0700 ~/.config/smenos/openrouter
umask 077
printf '{"api_key":"sk-or-v1-..."}\n' > ~/.config/smenos/openrouter/auth.json
```

Calls post to `<api_base>/chat/completions`
(`"api_base": "https://openrouter.ai/api/v1"`), omit `max_tokens` unless
`max_output_tokens` is set, and map `reasoning_effort` (`"none"` or `"off"`
sends `"reasoning": {"effort": "none"}`; any other value sends
`"reasoning": {"effort": "<value>"}`).

## Quickstart: Start a Run

1. Create a minimal problem package in `~/packages/my-problem` with a
   `problem.md`, a `judge.json`, and a sandboxed judge script under `judge/`:

   ```sh
   mkdir -p ~/packages/my-problem/judge

   cat > ~/packages/my-problem/problem.md <<'EOF'
   Submit a file named `points.json` containing a JSON array of 12 `[x, y]`
   points in `[0, 1] x [0, 1]` maximizing the minimum pairwise Euclidean
   distance. Submit with `submit points.json`.
   EOF

   cat > ~/packages/my-problem/judge/judge.py <<'EOF'
   import json, math, pathlib, sys

   try:
       pts = json.loads(pathlib.Path("points.json").read_text())
       assert isinstance(pts, list) and len(pts) == 12
       coords = [(float(p[0]), float(p[1])) for p in pts if len(p) == 2]
       assert len(coords) == 12
       assert all(0.0 <= x <= 1.0 and 0.0 <= y <= 1.0 for x, y in coords)
   except Exception as exc:
       print(json.dumps({"valid": False, "failure_reason": "invalid_submission", "notes": str(exc)}))
       sys.exit(0)

   best = min(
       math.hypot(coords[i][0] - coords[j][0], coords[i][1] - coords[j][1])
       for i in range(12) for j in range(i + 1, 12)
   )
   print(json.dumps({"valid": True, "measure": best}))
   EOF

   cat > ~/packages/my-problem/judge.json <<'EOF'
   {
     "sandbox": "bwrap",
     "command": "python3 \"$PACKAGE/judge/judge.py\"",
     "objective": { "kind": "single-direction", "direction": "higher" },
     "time_limit_seconds": 15,
     "memory_bytes": 536870912
   }
   EOF
   ```

2. Create a fresh run directory `~/runs/run-1` and write
   `~/runs/run-1/config.json` using absolute paths:

   ```json
   {
     "package": "/home/you/packages/my-problem",
     "agents": 4,
     "provider": "openrouter",
     "model": "openai/gpt-5",
     "reasoning_effort": "high",
     "minutes": 30,
     "budget_dollars": 25,
     "agent_program": "/home/you/smenos/target/release/agent",
     "agent_prompt": "/home/you/smenos/crates/agent/prompt.md",
     "auth_file": "/home/you/.config/smenos/openrouter/auth.json",
     "sandbox": "bwrap",
     "agent_memory_bytes": 2147483648,
     "restarts_max": 2,
     "continue_minutes_min": 2,
     "end_warning_minutes": 5,
     "judge_concurrency": 2,
     "prices": { "input": 1.25, "cached_input": 0.125, "output": 10.0 },
     "api_base": "https://openrouter.ai/api/v1",
     "bash_timeout_seconds": 120,
     "bash_timeout_seconds_max": 300,
     "bash_output_bytes_max": 40000,
     "context_window_tokens": 272000,
     "model_call_seconds_max": 900,
     "retries": 3,
     "retry_wait_seconds": 10,
     "refusals_max": 3
   }
   ```

3. Start the swarm. `swarm run` stays in the foreground until the run ends and
   prints `swarm: the run ended: <reason>` (`time`, `budget`, `usage_limit`,
   `judge_usage_limit`, `interrupted`, `agents_ended`, or `agents_finished`):

   ```sh
   target/release/swarm run ~/runs/run-1
   ```

4. Monitor progress from another terminal:

   ```sh
   target/release/swarm status ~/runs/run-1
   ```

5. To stop early, press Ctrl-C or send `SIGINT` / `SIGTERM` to `swarm run`.
   Signal `swarm run`, never the `swarm supervise` child directly: killing the
   supervisor directly writes no `end` event (`swarm status` reports `crashed`),
   and under `"sandbox": "none"` its agents would keep running.

The run directory holds `journal.jsonl`, `results/`, the objective baton
directory (`record/`, `frontier/`, or `catalog/`), `agents/<n>/`,
`traces/<n>.jsonl`, and `parts/<part>/`.

## Run Configuration (`config.json`)

Every key is required except `provider`, `auth_base`, `max_output_tokens`
(required for `"anthropic"`), `isolated`, `allow_host_network`,
`restart_window_minutes`, `continue_wait_seconds`, `continue_message`,
`end_warning_minutes`, `max_pending_per_agent`, `operating_principle`,
`roles`, `agent_memory_bytes`, `judge_proxy`, and `relay`. Any invalid key,
failed host preflight check, or malformed package refuses the run before any
agent starts.

| Key | Meaning |
|---|---|
| `package` | Absolute path to the [problem package](#problem-packages) directory. |
| `agents` | Number of agents, at least `1`. |
| `provider` | Optional. `"openai-responses"` (default), `"anthropic"`, or `"openrouter"`. A role may override it (together with `model`, `api_base`, `auth_file`, and `max_output_tokens` for `"anthropic"`). |
| `model` | Default model identifier agents call; non-empty. A role may override it. |
| `reasoning_effort` | Default reasoning effort agents request; non-empty. A role may override it. |
| `minutes` | Run duration in minutes. Above zero; fractions allowed. |
| `budget_dollars` | Worker + referee spend cap in USD. Above zero. Zero-priced subscription roles (`prices` all `0`) do not count toward `budget_dollars`. |
| `isolated` | Optional (default `false`). When `true`, omits the read-only objective baton directory (`record/`, `frontier/`, or `catalog/`) from `"bwrap"` agent sandboxes and `task.md` while keeping the baton updated on the host (`<run>/record/` is also omitted on `"single-direction"` runs when `relay` is active). |
| `agent_program` | Executable started for each agent: `target/release/agent`. |
| `agent_prompt` | System prompt file given to every agent (`crates/agent/prompt.md`). |
| `auth_file` | Default sign-in file. Its parent directory must exist. A role may override it. |
| `sandbox` | `"bwrap"` confines each agent's filesystem, PIDs, and (by default) network, masks `judge` and `judge.json` in `/package`, hides `<run>/config.json` and `<run>/results/`, exposes `.submit/<agent>/` read-write, and proxies model calls on the host; `"none"` runs agents with your host user access. |
| `allow_host_network` | Optional (default `false`). When `true` under `"sandbox": "bwrap"`, omits `--unshare-net` for agents (overridable per role) while keeping credentials on the host behind `/run/smenos-proxy.sock` and keeping judges isolated (`--unshare-net`). Refused with `"sandbox": "none"`. Leave `false` for untrusted packages. |
| `restarts_max` | Maximum failed-process restarts allowed for one agent within `restart_window_minutes`. `0` disables restarts. Fresh-transcript API rejections stop the agent immediately without consuming restarts. |
| `restart_window_minutes` | Optional (default `60`). Sliding window in minutes for `restarts_max`. Above zero; fractions allowed. |
| `continue_minutes_min` | A reply with fewer minutes remaining is not continued. Zero or more. |
| `continue_wait_seconds` | Optional (default `10`). Base wait in seconds before continuing an agent that exited `status 0` in under `4 * continue_wait_seconds` or without a tool call, and before restarting after a failure; doubles up to 32x on streaks. Inbox delivery wakes a waiting continue immediately; `0` disables backoff. |
| `continue_message` | Optional. Non-empty custom continuation inbox message (normalized to end with a newline), replacing the default `Continue.` / `The run continues.` text. |
| `end_warning_minutes` | Optional (default `0`). Minutes before the deadline when active agents receive an inbox warning. `0` disables it; positive values must be strictly less than `minutes`. |
| `judge_concurrency` | Parallel judgment limit, at least `1`. Values above `1` require `recheck` in `judge.json` whenever `judge.json` sets `"mount_results": true`. |
| `max_pending_per_agent` | Optional (default `1`, at least `1`). Maximum unstarted queued submissions (`preflight_pending` or `pending`) one `(agent, leg)` may hold at once; submitting at the cap retracts that leg's oldest unstarted submission with `replaced_by`. |
| `prices` | `{ "input", "cached_input", "output" }` in USD per million tokens, each zero or more. Overridable per role. |
| `operating_principle` | Optional. UTF-8 text file, non-blank, prepended to every agent's `task.md` before its role brief. |
| `roles` | Optional. Non-empty list of `{ "name", "count", "brief"? }` groups whose counts (`>= 1`) sum to `agents`. `name` is non-empty, not `"-"`, without whitespace or control characters; optional `brief` is a non-blank UTF-8 file outside any `auth_file` directory, appended under `## Brief`. Each group may also override `prices`, `provider`, `model`, `reasoning_effort`, `api_base`, `auth_base`, `auth_file`, `max_output_tokens`, and `allow_host_network`. |
| `agent_memory_bytes` | Optional. Memory limit in bytes per agent enforced via `systemd-run --user --scope`. Above zero. |
| `judge_proxy` | Optional. Non-empty map `{ "<name>": { "provider"?, "api_base", "auth_file", "auth_base"?, "timeout_seconds"? }, ... }` of host-authenticated Unix proxy sockets exposed read-only at `/run/smenos-proxy/<name>.sock` inside `"bwrap"` judge `command` and `recheck` stages (never inside `preflight` or agents), exporting `SWARM_PROXY_SOCKET_<UPPER_NAME>`, `SWARM_PROXY_SOCKETS`, and (when single or `"default"`) `SWARM_PROXY_SOCKET`. |
| `relay` | Optional. Clean-artifact relay loop and host Two-Gate Referee configuration (see [Relay Loop](#relay-loop)). |

`agent_program` is invoked as `<program> run <session>` in `agents/<n>/work/`
with `stdin` closed. `swarm` populates each agent session's `config.json` with
`provider`, `model`, `reasoning_effort`, `api_base`, `max_output_tokens`,
`workdir`, and either `proxy_socket` (under `"bwrap"`) or `auth_file` /
`auth_base` (under `"none"`), plus the pass-through agent keys below:

| Key | Meaning |
|---|---|
| `api_base` | Model API base URL (`https://api.openai.com/v1`, `https://api.anthropic.com/v1`, or `https://openrouter.ai/api/v1`). |
| `auth_base` | Optional (`"openai-responses"` only). OAuth refresh base URL; defaults to `https://auth.openai.com`. |
| `max_output_tokens` | Optional for `"openai-responses"` and `"openrouter"`, required above zero for `"anthropic"`. |
| `bash_timeout_seconds` | Default per-command timeout in seconds when the model omits `timeout_seconds`. Above zero. |
| `bash_timeout_seconds_max` | Maximum `timeout_seconds` the model may request. At least `bash_timeout_seconds`. |
| `bash_output_bytes_max` | Byte cap returned inline from one command; larger output is truncated in the middle and saved in full to a session file named in the tool result. |
| `context_window_tokens` | Maximum context tokens allowed after a turn; exceeding it restarts the transcript from `task.md` while keeping `work/` and saving the prior transcript file. |
| `model_call_seconds_max` | Timeout in seconds for one model call or token refresh. |
| `retries` | Transient-error retry limit per model call (lost connections not counted). |
| `retry_wait_seconds` | Pause in seconds before each retry. |
| `refusals_max` | Maximum API transcript-rejection recoveries (last-turn tool-output rollback or neutral reset) before failing (`0` fails immediately). |

## Relay Loop

Setting `relay` in `config.json` divides each agent's run into clean-workspace
legs supervised from the host:

| Key of `relay` | Meaning |
|---|---|
| `leg_budget_dollars` | Required. Maximum worker spend per leg (`> 0`). Reaching it resets the leg (`"reason": "leg_budget"`). |
| `leg_cap_warning_percent` | Optional (default `0`, `0..=99`). Percentage of `leg_budget_dollars` or `context_window_tokens` at which a one-time `leg_cap_warning` inbox notice is delivered; `0` disables it. |
| `plateau_threshold` | Optional (default `80`, `1..=100`). Minimum `plateau_score` required for a Two-Gate `"RESET"` verdict to reset the leg. |
| `min_tool_calls` | Optional (default `8`, at least `1`). Minimum `bash` tool calls in the current leg before qualitative referee checks run. |
| `referee_interval_seconds` | Optional (default `720`, at least `1`). Wall-clock interval after which new tool calls trigger a referee check even without `+5%` context growth. |
| `referee_reasoning_effort` | Optional (default `"medium"`). Non-empty reasoning effort used for stateless host referee and stretch-target calls. |
| `stretch_targets` | Optional (default `false`; `"single-direction"` only). Injects a numeric stretch target into `task.md` on leg 2+ once a valid record exists. |
| `hint_first_leg` | Optional (default `false`; requires `"stretch_targets": true`). Also injects a stretch target on leg 1 when `<package>/record/` seeds a valid record. |

While `relay` is active:

- **Cap warnings and hard resets**: Reaching `leg_cap_warning_percent` while
  still below 100% delivers a one-time wrap-up notice and logs
  `leg_cap_warning`. Reaching 100% of `leg_budget_dollars` (`"leg_budget"`) or
  `context_window_tokens` (`"context_window"`) latches a reset immediately
  (deferring only while an open `submit` `.tmp` staging directory makes strictly
  increasing byte progress within `bash_timeout_seconds`), as does a resumed
  turn that exits `status 0` with `0` tool calls and no unsettled submission
  (`"idle_turn"`).
- **Host Two-Gate Referee**: Once a leg reaches `min_tool_calls`, clears the
  stall headroom floor (`min(stalls, 4) * 10%` of `context_window_tokens`,
  wave-scaled as `pool_consecutive_stalls / agents` on shared runs or per-agent
  under `"isolated": true`), and has no unsettled submission in `preflight`,
  judging, or `recheck`, the supervisor runs the stateless Two-Gate Referee on
  `+5%` context growth, after `referee_interval_seconds` with new tool calls, or
  on a held `status 0` continuation. It inspects only the current leg's trace
  slice and settled verdicts (`$USD` redacted), logs `referee_check`, and resets
  the leg (`"referee"`) when both gates return `"RESET"` at or above
  `plateau_threshold`.
- **Clean `work/` seeding and stretch targets**: On `"single-direction"` runs
  with `relay`, `<run>/record/` stays on the host and is omitted from `"bwrap"`
  agent sandboxes and `task.md` (`frontier/` and `catalog/` remain mounted
  read-only unless `"isolated": true`). Every `leg_reset` freezes epoch-priced
  spend, deletes `agents/<n>/`, increments `leg`, and seeds `work/` exclusively
  from verified baton files: winning `record/` files on `single-direction`
  (measure noted in `task.md`), a `pareto-frontier` entry chosen by descending
  NSGA-II crowding distance, an empty `work/` on `catalog`, or
  `<package>/record/` under `"isolated": true`. When `stretch_targets` is
  enabled on `single-direction`, a stateless host call computes a numeric target
  across rotated `tight` / `medium` / `bold` tiers (with deterministic `2%` /
  `5%` / `9%` fallback and all prose discarded). Referee and stretch calls count
  toward `budget_dollars` and appear under `referee_spend` and `legs` in
  `swarm status`.

## Managing Live and Stopped Runs

### Extend a Live Run (`swarm extend`)

Raise the active part's deadline or budget cap, or adjust live
`judge_concurrency` over `<run>/control.sock` without stopping agents:

```sh
target/release/swarm extend ~/runs/run-1 \
  --add-minutes 30 --budget-dollars 120 --judge-concurrency 3
```

Shortening time, lowering `budget_dollars`, or raising `--judge-concurrency`
above `1` when `"mount_results": true` lacks `recheck` is refused. During
post-deadline judgment draining or `swarm drain` (unless stopped on
`judge_usage_limit` or interrupted), `--judge-concurrency` remains adjustable.
Extensions apply to the current part and log `run_extended`; update
`config.json` on disk before a later `swarm continue`.

### Modify or Replace One Live Agent (`swarm modify`, `swarm replace`)

Steer or reset a single slot without interrupting sibling agents:

```sh
target/release/swarm modify ~/runs/run-1 2 \
  --brief /abs/path/to/new_brief.md \
  --message "Pivot away from the current branch and test the new bound."

target/release/swarm replace ~/runs/run-1 1 \
  --role explorer-alt \
  --brief /abs/path/to/alt_brief.md
```

- `swarm modify` keeps the agent's session, transcript, and `work/`, updates
  `task.md` (`--brief <file>` or `--no-brief`) and session config, delivers any
  `--message` to its inbox, and restarts only that process if `--restart`,
  `--model`, `--reasoning-effort`, or `--prices` requires it.
- `swarm replace` stops that agent, deletes `agents/<agent>/` in place
  (preserving `traces/<agent>.jsonl` and `results/<agent>/`), freezes its
  epoch-priced spend, increments `leg` (`agent_replaced`), and starts a fresh
  session with any supplied `--brief`, `--no-brief`, `--role`, `--model`,
  `--reasoning-effort`, `--prices <in,cached,out>`, or `--message`.

### Continue a Stopped Run (`swarm continue`)

Resume any stopped or crashed run in the same run directory while preserving all
results, baton state, spend history, and surviving sessions:

1. Ensure the run has stopped (`swarm status` shows `ended` or `crashed`).
2. Optionally edit `config.json` (`minutes` sets the new part's duration;
   `budget_dollars` applies to the cumulative run; `agents` may stay equal or
   grow; `isolated` and `sandbox` must match the initial run; kept sessions must
   keep their `roles` name and `provider` unless replaced first with
   `swarm replace <run> <agent>`).
3. Run:

   ```sh
   target/release/swarm continue ~/runs/run-1
   ```

Each `run`, `continue`, and `drain` writes a sanitized part snapshot under
`<run>/parts/<part>/` (omitting `auth_file` and `auth_base`).

### Drain Pending Submissions (`swarm drain`)

Settle unjudged queued submissions on a stopped run (for example after
`judge_usage_limit` or an interrupted supervisor) without launching agents or
spending worker budget:

```sh
target/release/swarm drain ~/runs/run-1
target/release/swarm drain ~/runs/run-1 --max-submissions 5
```

`swarm drain` starts `judge_proxy` when configured, judges queued items up to
`judge_concurrency`, and ends with `drained`, `drain_limit`,
`judge_usage_limit`, or `interrupted`.

### Run a Standalone Agent (`agent run`)

`agent run <session>` runs one `bash`-only agent without `swarm`. Populate
`<session>/` with `prompt.md` (such as `crates/agent/prompt.md`), `task.md`
(sent as the first user message), and `config.json` containing the agent keys
plus `provider` (optional), `model`, `reasoning_effort`, `workdir`, and either
`auth_file` or `proxy_socket`:

```sh
target/release/agent run ~/sessions/s1 >> ~/sessions/s1/trace.jsonl
```

## Problem Packages

A package is a read-only directory:

| Entry | Purpose |
|---|---|
| `problem.md` | Formal problem statement, validity rules, and submission file contract. |
| `judge.json` | Judge configuration: `command`, `time_limit_seconds`, `memory_bytes`, `objective`, and optional `sandbox`, `mount_results`, `preflight`, and `recheck` (unknown keys refused). Masked inside `"bwrap"` agent sandboxes. |
| `judge/` (or auxiliary files) | Judge scripts and private test data (`judge` is masked inside `"bwrap"` agent sandboxes and must contain no external symlinks or hardlinks outside `judge`; place agent-readable files outside `judge`). |
| `record/` | Optional starting baseline (regular files only, at least one; `record.json` reserved on `single-direction`), judged as `result 0` before agents start. |

| Key of `judge.json` | Meaning |
|---|---|
| `command` | Shell command run with `sh` in a fresh copy of one submission's files. |
| `sandbox` | Optional (`"none"` default, or `"bwrap"`). `"bwrap"` runs stages with `--unshare-pid`, `--unshare-net`, `--clearenv`, read-only `/package`, writable workdir, `/tmp`, and `HOME`, optional `/results`, and optional `judge_proxy` sockets. |
| `mount_results` | Optional (`false` default; requires `"sandbox": "bwrap"`). Mounts `<run>/results` read-only at `/results` (`$SWARM_RESULTS=/results`). Requires `recheck` when `judge_concurrency > 1`. |
| `preflight` | Optional `{ "command", "time_limit_seconds", "memory_bytes" }` stage run asynchronously outside `judge_concurrency` with `$SWARM_PREFLIGHT=1`, `--unshare-net`, read-only submission workdir, and no `judge_proxy` sockets. Exit `0` enqueues for `command`; non-zero exit or OOM settles immediately as `invalid` (`"preflight"`), and timeout settles as `invalid` (`"judge_timeout"`). |
| `recheck` | Optional `{ "command", "time_limit_seconds", "memory_bytes" }` serial commit-lane stage run in arrival order whenever a `valid` or `"scientific"` `invalid` submission finishes after another commit landed while `command` was running. Receives read-only `$SWARM_JUDGMENT` and `$SWARM_COMMIT_DELTA`. |
| `objective` | `{"kind": "single-direction", "direction": "higher" \| "lower", "min_delta"?: <number >= 0>}`, `{"kind": "pareto-frontier", "metrics": {"<name>": "higher" \| "lower", ...}, "epsilon"?: {...}, "max_entries"?: <int >= 1>}`, or `{"kind": "catalog"}`. Baton metadata files (`record.json`, `frontier.json`, `catalog.json`) omit judge `notes`, `agent`, and timestamps. |
| `time_limit_seconds` | Per-submission `command` timeout in seconds (`> 0`); exceeding it settles as `invalid` (`"judge_timeout"`). |
| `memory_bytes` | Per-submission `command` memory limit in bytes (`> 0`) enforced via `systemd-run --user --scope` (`OOMPolicy=kill`). |

### Verdicts, Queue Control, and Withdrawals

The last non-blank line of `command`'s (or `recheck`'s) standard output is the
judgment JSON:

| Judge output / exit | Outcome |
|---|---|
| `{"valid": true, "measure": 17}` | Valid scalar result (`single-direction`). |
| `{"valid": true, "metrics": {"gap": 5.35, "work": 86.59}}` | Valid multi-metric result (`pareto-frontier`). |
| `{"valid": true, "dedup_key": "auth/jwt-none", "tags": {"severity": "high"}}` | Valid catalog finding (`catalog`). |
| `{"valid": false, "notes": "..."}` | Invalid (`"scientific"` by default, or optional `"failure_reason"` of `"scientific"`, `"invalid_submission"`, or `"judge_refusal"`). |
| Empty or non-JSON last line / non-zero exit (except `3`) | Invalid (`"judge_error"`). |
| Exit status `3` | Provider usage limit: submission stays pending and run ends with `judge_usage_limit`. |
| Exceeds `time_limit_seconds` | Killed; invalid (`"judge_timeout"`). |

- **Judge spend tracking**: Any `command` or `recheck` JSON line may include
  `"spend_dollars": <number >= 0>`. `$SWARM_JUDGMENT` strips `spend_dollars` so
  pass-through `recheck` scripts never double-count; total judge spend is logged
  as `judge_spend_dollars` and reported separately as `judge_spend` in
  `swarm status`.
- **Leg-local queue commands**: Inside `work/`, agents call `submit <file>...`,
  `submit --replaces <n> <file>...`, `retract <n>`, and `results` (scoped to the
  current `(agent, leg)`).
- **Withdrawing earlier results**: A `"valid": true` or `"scientific"`
  `"valid": false` judgment may include `"withdraws": [3, 7]`, naming active
  valid result IDs (`0` included for `<package>/record/`) to supersede or
  refute. Withdrawn results leave `record/`, `frontier/`, or `catalog/` (and in
  `catalog` mode, `withdraws` apply before checking `dedup_key` collisions).

### Coding-Agent Skill

The repository includes `.agents/skills/create-research-package/SKILL.md`, a
skill for coding agents covering problem-contract structure, tiered `bwrap`
judges (`preflight`, `command`, `recheck`), and `relay` configuration.

## Development

```sh
make check   # policy, rustfmt, and clippy
make ci      # checks plus full agent and swarm end-to-end test suites
```

The `swarm` end-to-end test suite requires `bwrap` and `systemd-run --user`.

## License

Released under the [MIT License](LICENSE).
