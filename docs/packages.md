# Packages, Judges, and Referees

A package is a portable directory defining what the swarm solves, the roles and
starter files given to workers, the executable **Judge** that verifies
submissions, and the **Referee** that manages legs and stall detection.
Packages contain zero model names, credential accounts, API URLs, or dollar
figures. Scaffold a starter package with `smenos init-package <dir>` (passing
`--objective single-direction`, `pareto-frontier`, or `catalog`, and
`--referee relay` or `plateau`), and validate any package or run directory with
`smenos check <package-or-run> [--json]`.

## Package Directory Layout

Worker sandboxes use an explicit allowlist rather than exposing the package
root: only `<package>/public/` is exposed read-only at `$PACKAGE` (`/package`
on Linux `"bwrap"`, `<package>/public` or an empty `0555` directory on macOS
`"seatbelt"`), and `<package>/workspace/` seeds each worker's writable `work/`
directory via `bwrap --overlay` on Linux or a safe regular-file copy.

| Entry | Required | Visibility under `"bwrap"` | Purpose |
|---|---|---|---|
| `manifest.json` | yes | Host only (never mounted in workers or judge) | Package roles, resource requirements, tagged `objective`, single-executable `judge`, and `referee`. Unknown keys are refused. |
| `brief.md` | yes | Embedded into every worker's `task.md` | Shared problem statement, domain constraints, and submission file contract. |
| `roles/<role>.md` | optional | Embedded into `task.md` for matching slots | Role-specific addendum layered after `brief.md` for slots assigned to `<role>`. |
| `public/` | optional | Worker (`ro` at `/package`) & Judge (`ro` at `/package/public`) | Public datasets, simulators, and shared helpers. Must contain no symlinks escaping `public/` and no hardlinks shared with `judge/` or `referee/`. |
| `workspace/` | optional | Worker (`rw` lower layer of `work/`) & Judge (`ro`) | Per-slot writable starter files or pre-built repositories layered under `agents/<n>/work/` via `bwrap --overlay`. Regular files and directories only. |
| `baseline/` | optional | Judged at startup (`result 0`) & Judge (`ro`) | Initial baseline regular files (`record.json` and `rejected.json` are reserved on `single-direction`), judged as `submission_id: 0` before workers start. |
| `judge/` | optional | Judge only (`ro` at `/package/judge`; unmounted in workers) | Judge executable, private tests, and hidden evaluation seeds. Symlinks must stay within `judge/`. |
| `referee/` | optional | Custom referee only (`ro` at `/package/referee`; unmounted in workers & judge) | Optional custom referee executable invoked by `manifest.json` `referee.command`. Symlinks must stay within `referee/`. |

## `manifest.json` Schema

```json
{
  "roles": {
    "builder": "blind",
    "prover": "observe"
  },
  "requires": {
    "cpus": 1.0,
    "memory_bytes": 1073741824,
    "context_tokens": 200000
  },
  "objective": {
    "kind": "catalog",
    "rank": { "direction": "higher", "min_delta": 2.0 }
  },
  "judge": {
    "command": "python3 \"$PACKAGE/judge/judge.py\"",
    "concurrency": 2,
    "time_limit_seconds": 120,
    "memory_bytes": 2147483648
  },
  "referee": "relay"
}
```

| Key of `manifest.json` | Default | Meaning |
|---|---|---|
| `roles` | `{"worker": "seed"}` (`"observe"` on `catalog`) | Non-empty map of role names to default baton visibility: `"blind"`, `"observe"`, or `"seed"` (`"seed"` is refused on `catalog`; `"blind"` is refused on `single-direction`). Preserves declaration order for round-robin slot assignment. |
| `requires` | none | Optional `{ "cpus"?, "memory_bytes"?, "context_tokens"? }` intrinsic minimums checked by `smenos check` and `smenos run`. |
| `objective` | required | Tagged objective object: `single-direction`, `pareto-frontier`, or `catalog`. |
| `judge` | required | `{ "command", "concurrency"?: 1..64, "sandbox"?: "os" \| "bwrap" \| "seatbelt" \| "none", "time_limit_seconds", "memory_bytes" }` single executable specification (`sandbox` defaults to `"os"`, resolving to `"bwrap"` on Linux and `"seatbelt"` on macOS). |
| `referee` | `"relay"` | `"relay"` or `{"command": "...", "scope"?: "slot" \| "swarm", "every_seconds"?: 60, "check_every_turns"?: <n>, "sandbox"?: "os" \| "bwrap" \| "seatbelt" \| "none", "time_limit_seconds"?: 60, "memory_bytes"?: 536870912}`. |

## Baton Visibility Modes (`"blind"`, `"observe"`, `"seed"`)

Each role declares how assigned slots interact with the active baton directory
(`record/`, `frontier/`, or `catalog/`), overridable in `config.json` per run
or per `agents` entry:

- **`"blind"`**: Starts `work/` strictly from `workspace/`, excludes the slot's
  rejections from `<baton>/rejected.json`, and omits peer standings from inbox
  notices and `results` output so independent exploration never anchors on
  peers. Forbidden on `single-direction` packages (use `"seed"` or `"observe"`).
  On `pareto-frontier` (and `catalog` leg `1`), `/baton` and `$SMENOS_BATON` are
  omitted; on `catalog` legs `k >= 2`, `/baton` exposes a read-only
  `self_settled.json` listing only that same slot's own prior-leg accepted
  `{"key", "score"?}` entries (`0` peer entries, `0` peer rejections).
- **`"observe"`**: Mounts the live active baton directory read-only at `/baton`
  (`$SMENOS_BATON=/baton`, including `rejected.json` from non-blind slots)
  while starting and resetting `work/` cleanly from `workspace/`.
- **`"seed"`**: Snapshots the active baton directory at leg start into a
  read-only `/baton` mount (frozen for the duration of the leg under `"bwrap"`)
  and copies the winning baton files (`record/` or a crowding-selected
  `frontier/<id>/` entry) on top of `work/` at the start of each leg. Forbidden
  on `catalog` packages.

## Objectives and Baton Directories

Baton index files (`record.json`, `frontier.json`, `catalog.json`) omit judge
`feedback`, `summary`, `agent`, and timestamps so judge prose never anchors
sibling workers. The most recent 128 non-blind rejections are summarized in
`<baton>/rejected.json` (`[{"id", "code"?, "feedback"}, ...]`, with per-entry
feedback truncated to 2 KiB while full feedback stays in `<run>/results/`).

### 1. `single-direction` (`<run>/record/`)

```json
{ "kind": "single-direction", "direction": "higher", "min_delta": 0.0 }
```

- `direction`: `"higher"` or `"lower"`.
- `min_delta`: Optional finite threshold (`>= 0`, default `0`). A valid
  submission replaces the active record only when it improves in `direction` by
  strictly more than `min_delta` (`|score - held| > min_delta`).
- Baton layout: `<run>/record/` holds the winning submission's files,
  `record.json` (`{"id": <u64>, "measure": <f64>}`), and `rejected.json`.
  `record.json` and `rejected.json` (matched case-insensitively) are reserved
  file names in submissions.

### 2. `pareto-frontier` (`<run>/frontier/`)

```json
{
  "kind": "pareto-frontier",
  "metrics": {
    "accuracy": { "direction": "higher", "min_delta": 0.001 },
    "latency_ms": { "direction": "lower", "min_delta": 0.5 }
  },
  "max_entries": 16
}
```

- `metrics`: Non-empty map of metric names to `"higher"`, `"lower"`, or
  `{ "direction": "higher"|"lower", "min_delta"?: <num >= 0> }`. A candidate
  enters the frontier only if no active entry dominates it and it surpasses any
  otherwise-tying frontier point beyond `min_delta` on at least one axis.
- `max_entries`: Optional integer (`>= 1`). Thins excess non-dominated points
  via normalized L1 NSGA-II crowding distance while preserving axis extremes.
- **Diversity archive design**: Never scalarize orthogonal multi-bottleneck
  research or engineering targets (for example via weighted or Chebyshev
  distance-to-goal) into `single-direction`: scalarizing discards off-diagonal
  stepping stones, whereas `pareto-frontier` preserves extreme building blocks
  so `"observe"` builders can compose them across legs. Size per-metric
  `min_delta` coarser than intra-family hyperparameter noise and keep
  `max_entries` compact (`10-12` rather than `25+`) so minor curve retunes stay
  off the active frontier (covered candidates settle as `valid` without
  replacing frontier points) and the archive fills with distinct mechanisms; to
  reject covered points at `$0` before an LLM call, check
  `$SMENOS_BATON/frontier.json` inside `judge.py`.
- Baton layout: `<run>/frontier/frontier.json` (`[{"id": <u64>, "metrics":
  {...}}, ...]`), `rejected.json`, and `<run>/frontier/<id>/` file directories.

### 3. `catalog` (`<run>/catalog/`)

```json
{
  "kind": "catalog",
  "rank": { "direction": "higher", "min_delta": 1.0 }
}
```

- `rank`: Optional metric spec (`"higher"`, `"lower"`, or `{"direction",
  "min_delta"?}`). When `rank` is omitted, each canonical `key` holds its first
  active valid submission unless explicitly withdrawn via `withdraws`
  (re-submitting an active `key` without withdrawing it settles as `invalid`
  with `"code": "duplicate_key"`). When `rank` is set, every valid judgment
  provides a numeric `score` alongside `key`; higher-ranked submissions
  improving beyond `min_delta` automatically supersede the active entry for
  that `key`, and withdrawing the top entry falls back to the highest-ranked
  remaining non-withdrawn valid entry for that `key`.
- Baton layout: `<run>/catalog/catalog.json` (`[{"id": <u64>, "key": "...",
  "score"?: <f64>}, ...]`), `rejected.json`, and `<run>/catalog/<id>/` file
  directories.

## Single-Executable Judge Contract (`JudgeInput` -> `JudgeOutput`)

Every submission is evaluated by `manifest.json` `judge.command` (up to
`judge.concurrency` submissions in parallel). Fast deterministic checks, build
gates, simulations, or LLM calls compose inside that single executable. For
large swarms with slow LLM judges, scale `judge.concurrency` proportionally
(`~1` judge worker per `4-5` agents, e.g. `6-8` for `30` agents) alongside `$0`
preflight filtering before any `$SMENOS_PROXY_SOCKET` call.

### Judge Environment and Standard Input

`judge.command` receives a single `JudgeInput` JSON object on `stdin`:

```text
{"submission_id": 12, "agent": 2, "role": "prover", "leg": 1}
```

(`baseline/` at startup passes `{"submission_id": 0, "agent": null, "role":
null, "leg": null}`.)

| Environment variable | When set | Value |
|---|---|---|
| `PACKAGE` | Always | `/package` package root under `"bwrap"` or canonical package path under `"seatbelt"` (`manifest.json`, `.git`, and `referee/` masked/denied; workers instead receive `<package>/public/` at `$PACKAGE`), or canonical package path under `"none"`. |
| `SMENOS_SUBMISSION` | Always | Read-only submission directory (`/submission` under `"bwrap"`, staged submission path under `"seatbelt"` or `"none"`, also current working directory; write temporary build artifacts to `$TMPDIR` or `/tmp`). |
| `SMENOS_BATON` | Always | Immutable point-in-time read-only snapshot of active `record/`, `frontier/`, or `catalog/` (`/baton` under `"bwrap"`, `<run>/judge-baton/<id>` under `"seatbelt"`), or host baton directory under `"none"`. |
| `SMENOS_PROXY_SOCKET` | When `config.json` sets `judge_model` | `/run/smenos-proxy.sock` (`"bwrap"`) or host Unix socket path (`"seatbelt"` / `"none"`), metered on the host against `judge_budget_dollars`. |
| `SMENOS_JUDGE_MODEL` | When `config.json` sets `judge_model` | Configured judge model identifier (for example `"gpt-5.4"` or `"claude-opus-4-6"`), keeping package judges model-agnostic. |
| `SMENOS_JUDGE_PROVIDER` | When `config.json` sets `judge_model` | Configured judge provider (`"openai-responses"`, `"anthropic"`, or `"openrouter"`), selecting `/responses`, `/messages`, or `/chat/completions`. |
| `SMENOS_RUN` | `"sandbox": "none"` only | Host `<run>` directory path; never set under `"bwrap"` or `"seatbelt"`. |

### Judge Standard Output (`JudgeOutput`)

The last non-blank line printed to `stdout` must be one JSON object (unknown
fields, including self-reported `spend_dollars`, are rejected as
`invalid_output`; LLM spend is metered exclusively on the host proxy):

| Exit / Last `stdout` JSON line | Settled verdict |
|---|---|
| Exit `0`, `{"status": "valid", "score": 17.4, "withdraws"?: [...], "feedback"?: "...", "summary"?: "..."}` | `valid` on `single-direction` (`score` finite). |
| Exit `0`, `{"status": "valid", "score": {"a": 1.2, "b": 3.4}, "withdraws"?: [...], ...}` | `valid` on `pareto-frontier` (exact keys of `objective.metrics`, all finite). |
| Exit `0`, `{"status": "valid", "key": "k", "score"?: 9.5, "withdraws"?: [...], ...}` | `valid` on `catalog` (`score` required iff `objective.rank` is set; duplicate unranked active `key` settles as `invalid` / `"duplicate_key"`, while non-improving ranked entries remain valid fallback candidates). |
| Exit `0`, `{"status": "invalid", "code"?: "narrow_scope", "feedback": "...", "summary"?: "..."}` | `invalid` (domain or submission rejection; `feedback` goes to the author and non-blind `rejected.json`, while `summary` stays in host metadata). |
| Exit `0`, `{"status": "retry", "feedback"?: "device busy"}` | Re-queued automatically up to 3 total attempts; a 3rd retry settles as `judge_fault` (`judge_error`). |
| Exit `3` or upstream `judge_model` quota response | Provider usage limit: submission stays pending and run ends with `judge_usage_limit`. |
| Non-zero exit, OOM kill, timeout, empty `stdout`, malformed JSON, or invalid `withdraws` | `judge_fault` (`judge_error`, `judge_timeout`, `invalid_output`, or `invalid_withdrawal`), tracked separately from domain `invalid` rejections. |

## Composable Referee (`"relay"` or Executable `command`)

The referee governs leg resets and stall termination (defaulting to `"relay"`
in `manifest.json`, overridable via `referee` in `config.json`). Legacy
`"plateau"` and `{"kind": ...}` referee specs are rejected; scaffold a custom
plateau referee script with `smenos init-package <dir> --referee plateau`.

1. **`"relay"` (default, `$0` LLM cost)**:
   - Sends a one-time `85%` wrap-up warning to `$SMENOS_SESSION/inbox` when a
     leg reaches `85%` of `context_window_tokens` or `leg_dollars` (instructing
     the worker to call `submit` only if its candidate passes all package
     checks and otherwise stop cleanly before the leg resets).
   - Resets the leg at `100%` of `context_window_tokens` or `leg_dollars`,
     archiving regular non-symlink files from `work/` (up to `2 MiB`) into
     `<run>/leg-archives/<agent>/<leg>/` and pausing the slot if an unsettled
     submission is in flight until it settles.
   - When a worker exits `0` after doing work with no unsettled submission,
     delivers one wrap-up inbox prompt and rotates the leg cleanly
     (`"completed"`) if the worker exits `0` again with `0` tool calls on that
     wrap-up turn (or after `2` consecutive `<= 2`-tool-call `exit 0` turns).
     When `config.json` sets `min_leg_fraction`, early `exit 0` turns below
     that fraction of `context_window_tokens` (and `leg_dollars` when set) keep
     `work/` intact and prompt same-leg continuation unless the worker replies
     twice consecutively with `0` tool calls, while carrying slot-local
     `LEG_SUMMARY.md` and `PRIOR_LEGS.md` into `work/` on leg `>= 2`.
   - Recovers from mid-leg classifier refusals (structured `refused` session
     exits after `>= 5` tool calls): when the start made `>= 3` tool calls and
     fewer than `6` in-place recoveries have occurred on the leg, continues on
     the same leg with `work/` preserved after the session's transcript reset;
     otherwise escalates to a clean `"refusal"` leg reset, while failing fast
     on early (`< 5` tool calls) refusals.
   - Stops the run (`stalled`) when `stall_dollars` elapses without baton
     movement or when all active slots quiesce (repeated `0`-tool-call exits
     within a leg, or `2` consecutive zero-submission `"completed"` legs with
     `0` unsettled submissions on non-`"blind"` slots).
2. **Executable command** (`{"command": "...", "scope"?: "slot" | "swarm",
   "every_seconds"?: 60, "check_every_turns"?: <n>, "sandbox"?: "bwrap",
   "time_limit_seconds"?: 60, "memory_bytes"?: 536870912}`):
   - When neither `every_seconds` nor `check_every_turns` is set,
     `every_seconds` defaults to `60`. When both are set, a check fires when
     either threshold elapses.
   - Executes inside a `"bwrap"` sandbox by default (`PACKAGE=/package`
     exposing `public/` and `referee/` read-only, persistent writable
     `$SMENOS_REFEREE_STATE=/referee-state`, `--unshare-net`).
   - For `"scope": "slot"` (default), receives `SlotRefereeInput` JSON on
     `stdin` (`scope`, `agent`, `role`, `baton`, `leg`, `tool_calls`,
     `leg_submissions`, `leg_valid_submissions`, `leg_elapsed_seconds`,
     `leg_budget_fraction`, `context_fraction`, `work_inventory`,
     `work_total_files`, `work_inventory_truncated`, `recent_trace`,
     `visible_results` capped to the 64 most recent entries,
     `visible_results_total`, `referee_warn_count`, and `active_baton_ids`). On
     `"blind"` slots, `$SMENOS_BATON` is omitted, `active_baton_ids` is
     omitted, `visible_results` contains only that agent's own submissions, and
     `leg_budget_fraction` hides raw USD. Cross-slot actions and `stop_run` are
     discarded (`stale_discarded: true`).
   - For `"scope": "swarm"`, receives `SwarmRefereeInput` JSON on `stdin`
     (`scope`, `elapsed_seconds`, `remaining_seconds`, `spent_dollars`,
     `budget_dollars`, `stall_dollars`, `dollars_since_last_move`,
     `seconds_since_last_move`, `total_submissions`, `valid_submissions`,
     `active_baton_ids`, and `agents`) with read-only `$SMENOS_BATON=/baton`.
     `warn_agent` actions targeting `"blind"` slots are discarded
     (`stale_discarded: true`).
   - When `config.json` sets `referee_model` (requires `sandbox: "bwrap"`),
     `smenos` mounts a host-authenticated `/run/smenos-proxy.sock`
     (`$SMENOS_PROXY_SOCKET`, `$SMENOS_REFEREE_MODEL`,
     `$SMENOS_REFEREE_PROVIDER`, and optional
     `$SMENOS_REFEREE_MAX_OUTPUT_TOKENS`) metered against `budget_dollars` into
     `<run>/proxy-usage/referee.json`.
   - Parses `RefereeOutput` JSON from `stdout`:

```text
{"actions": [
  {"kind": "warn_agent", "agent": 1, "message": "Wrap up current experiment."},
  {"kind": "reset_leg", "agent": 2, "reason": "Stuck on dead-end branch."},
  {"kind": "stop_run", "reason": "Target threshold reached."}
]}
```

## Worker Commands (`submit`, `results`) and Local Judge Testing

Workers receive `submit` and `results` on `PATH` plus `$SMENOS_RUN`,
`$SMENOS_AGENT`, `PACKAGE`, `$SMENOS_SESSION`, and (when not `"blind"`, or on
`"blind"` `catalog` legs `>= 2`) `$SMENOS_BATON`. Test a package judge locally
inside its configured sandbox before launching a swarm:

```sh
smenos check <package-or-run> [--json]
smenos test-judge <package> [<submission-dir>] \
  [--model <provider>:<model>[:<account>]] [--api-base <url>] \
  [--baton <dir>] [--role <role>] [--expect <valid|invalid>] [--json]
```

When `<submission-dir>` is omitted, `smenos test-judge` evaluates
`<package>/baseline/` (exiting `0` when settled matches `--expect`, defaulting
to `"valid"`, and `1` otherwise). When `<submission-dir>` is provided, pass
`--baton <dir>` to test against an explicit baton snapshot (otherwise any
`<package>/baseline/` is judged and staged first) and `--role <role>` to test a
specific manifest role. When `--model` is supplied (requires `"bwrap"` or
`"seatbelt"`, with optional `--api-base <url>`), `smenos` starts a temporary
host-authenticated `$SMENOS_PROXY_SOCKET` listener (capped at `$5` safety
budget) and exports `$SMENOS_JUDGE_MODEL` and `$SMENOS_JUDGE_PROVIDER`. Dispatch
on `$SMENOS_JUDGE_PROVIDER` over `http.client.HTTPConnection` + `socket.AF_UNIX`
and convert mid-stream chunked disconnects into `{"status": "retry"}`:

```python
import http.client
import json
import os
import socket


class UnixHTTPConnection(http.client.HTTPConnection):
    def __init__(self, socket_path, timeout=120):
        super().__init__("localhost", timeout=timeout)
        self._socket_path = socket_path

    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._socket_path)
        self.sock = sock


def query_judge_proxy(prompt_text):
    provider = os.environ.get("SMENOS_JUDGE_PROVIDER", "openai-responses")
    model = os.environ["SMENOS_JUDGE_MODEL"]
    if provider == "anthropic":
        path = "/messages"
        payload = {
            "model": model,
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": prompt_text}],
        }
    elif provider == "openrouter":
        path = "/chat/completions"
        payload = {
            "model": model,
            "messages": [{"role": "user", "content": prompt_text}],
        }
    else:
        path = "/responses"
        payload = {
            "model": model,
            "input": [{"role": "user", "content": prompt_text}],
            "store": False,
        }
    conn = UnixHTTPConnection(os.environ["SMENOS_PROXY_SOCKET"])
    try:
        conn.request(
            "POST",
            path,
            body=json.dumps(payload),
            headers={"Content-Type": "application/json"},
        )
        raw = conn.getresponse().read().decode("utf-8")
    except (http.client.IncompleteRead, ConnectionError, TimeoutError, OSError) as exc:
        print(json.dumps({"status": "retry", "feedback": f"proxy interrupted: {exc}"}))
        raise SystemExit(0)
    finally:
        conn.close()
    data = json.loads(raw)
    if provider == "anthropic":
        return "".join(
            b.get("text", "") for b in data.get("content", []) if b.get("type") == "text"
        )
    if provider == "openrouter":
        return data["choices"][0]["message"]["content"]
    if isinstance(data.get("output_text"), str):
        return data["output_text"]
    parts = []
    for item in data.get("output", []):
        for c in item.get("content", []):
            if isinstance(c.get("text"), str):
                parts.append(c["text"])
    return "".join(parts)


if os.environ.get("SMENOS_PROXY_SOCKET"):
    _text = query_judge_proxy('Reply {"verdict": "VALID"} or {"verdict": "INVALID"}.')
```
