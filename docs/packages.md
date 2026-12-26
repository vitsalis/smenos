# Packages, Judges, and Referees

A package is a portable directory defining what the swarm solves, the roles and
starter files given to workers, the executable **Judge** that verifies
submissions, and the **Referee** that manages legs and stall detection.
Packages contain zero model names, credential accounts, API URLs, or dollar
figures. Scaffold a starter package with `smenos init-package <dir>` (passing
`--objective single-direction`, `pareto-frontier`, or `catalog`), and validate
any package or run directory with `smenos check <package-or-run> [--json]`.

## Package Directory Layout

Worker sandboxes use an explicit allowlist rather than mounting the package
root: only `<package>/public/` is mounted read-only at `/package` (or an empty
read-only `tmpfs` when `public/` is absent), and `<package>/workspace/` seeds
each worker's writable `work/` directory via `bwrap --overlay` (or a safe
regular-file copy fallback).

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
    "sandbox": "bwrap",
    "time_limit_seconds": 120,
    "memory_bytes": 2147483648
  },
  "referee": "relay"
}
```

| Key of `manifest.json` | Default | Meaning |
|---|---|---|
| `roles` | `{"worker": "seed"}` (`"observe"` on `catalog`) | Non-empty map of role names to default baton visibility: `"blind"`, `"observe"`, or `"seed"` (`"seed"` is refused on `catalog`). Preserves declaration order for round-robin slot assignment. |
| `requires` | none | Optional `{ "cpus"?, "memory_bytes"?, "context_tokens"? }` intrinsic minimums checked by `smenos check` and `smenos run`. |
| `objective` | required | Tagged objective object: `single-direction`, `pareto-frontier`, or `catalog`. |
| `judge` | required | `{ "command", "concurrency"?: 1..64, "sandbox"?: "bwrap", "time_limit_seconds", "memory_bytes" }` single executable specification. |
| `referee` | `"relay"` | `"relay"`, `"plateau"`, `{"kind": "plateau", "check_every_turns"?: 25}`, or `{"command": "...", "sandbox"?: "bwrap", "time_limit_seconds"?: 60, "memory_bytes"?: 536870912}`. |

## Baton Visibility Modes (`"blind"`, `"observe"`, `"seed"`)

Each role declares how assigned slots interact with the active baton directory
(`record/`, `frontier/`, or `catalog/`), overridable in `config.json` per run
or per `agents` entry:

- **`"blind"`**: Omits `/baton` and `$SMENOS_BATON` from the worker sandbox and
  `task.md`, starts `work/` strictly from `workspace/`, excludes the slot's
  rejections from `<baton>/rejected.json`, and omits peer standings from inbox
  notices and `results` output so independent exploration never anchors on
  peers.
- **`"observe"`**: Mounts the active baton directory read-only at `/baton`
  (`$SMENOS_BATON=/baton`, including `rejected.json` from non-blind slots)
  while starting and resetting `work/` cleanly from `workspace/`.
- **`"seed"`**: Mounts `/baton` read-only and copies the active winning baton
  files (`record/` or a crowding-selected `frontier/<id>/` entry) on top of
  `work/` at the start of each leg. Forbidden on `catalog` packages.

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
  `record.json` and `rejected.json` are reserved file names in submissions.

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
gates, simulations, or LLM calls compose inside that single executable.

### Judge Environment and Standard Input

`judge.command` receives a single `JudgeInput` JSON object on `stdin`:

```text
{"submission_id": 12, "agent": 2, "role": "prover", "leg": 1}
```

(`baseline/` at startup passes `{"submission_id": 0, "agent": null, "role":
null, "leg": null}`.)

| Environment variable | When set | Value |
|---|---|---|
| `PACKAGE` | Always | `/package` package root under `"bwrap"` (`manifest.json`, `.git`, and `referee/` masked; note workers mount `<package>/public/` at `/package` instead), or canonical package path under `"none"`. |
| `SMENOS_SUBMISSION` | Always | `/submission` read-only under `"bwrap"` (also current working directory; write temporary build artifacts to `/tmp`), or staged copy path under `"none"`. |
| `SMENOS_BATON` | Always | `/baton` under `"bwrap"` (immutable point-in-time read-only snapshot of active `record/`, `frontier/`, or `catalog/`), or host baton directory under `"none"`. |
| `SMENOS_PROXY_SOCKET` | When `config.json` sets `judge_model` | `/run/smenos-proxy.sock` (`"bwrap"`) or host Unix socket path (`"none"`), metered on the host against `judge_budget_dollars`. |
| `SMENOS_JUDGE_MODEL` | When `config.json` sets `judge_model` | Configured judge model identifier (for example `"gpt-5.4"` or `"claude-opus-4-6"`), keeping package judges model-agnostic. |
| `SMENOS_JUDGE_PROVIDER` | When `config.json` sets `judge_model` | Configured judge provider (`"openai-responses"`, `"anthropic"`, or `"openrouter"`), selecting `/responses`, `/messages`, or `/chat/completions`. |
| `SMENOS_RUN` | `"sandbox": "none"` only | Host `<run>` directory path; never set under `"bwrap"`. |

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

## Composable Referee (`"relay"`, `"plateau"`, or Custom `command`)

The referee governs leg resets and stall termination (defaulting to `"relay"`
in `manifest.json`, overridable via `referee` in `config.json`):

1. **`"relay"` (default, `$0` LLM cost)**:
   - Sends a one-time `85%` wrap-up warning to `$SMENOS_SESSION/inbox` when a
     leg reaches `85%` of `context_window_tokens` or `leg_dollars`.
   - Resets the leg at `100%` of `context_window_tokens` or `leg_dollars`,
     pausing the slot if an unsettled submission is in flight until it settles.
   - `exit 0` always continues in place with `work/` intact.
   - Stops the run (`stalled`) when `stall_dollars` elapses without baton
     movement or when all active slots quiesce (`0` tool calls on a resumed
     turn with `0` unsettled submissions).
2. **`"plateau"` or `{"kind": "plateau", "check_every_turns": 25}`**:
   - Adds periodic stateless two-gate transcript checks every
     `check_every_turns` worker tool calls (via `referee_model` or the default
     worker model at `"medium"` reasoning effort). If a submission arrives
     while a discretionary check is in flight, stale `"RESET"` recommendations
     are discarded.
3. **Custom command** (`{"command": "...", "sandbox"?: "bwrap",
   "time_limit_seconds"?: 60, "memory_bytes"?: 536870912}`):
   - Executes inside a `"bwrap"` sandbox by default (`PACKAGE=/package`
     exposing `public/` and `referee/` read-only, `SMENOS_BATON=/baton`
     read-only, `--unshare-net`, and no credentials or proxy sockets), reading
     `RefereeInput` JSON on `stdin` (`elapsed_seconds`, `remaining_seconds`,
     `spent_dollars`, `budget_dollars`, `stall_dollars`,
     `dollars_since_last_move`, `seconds_since_last_move`, `total_submissions`,
     `valid_submissions`, `active_baton_ids`, and `agents`) and parsing
     `RefereeOutput` JSON from `stdout`:

```text
{"actions": [
  {"kind": "warn_agent", "agent": 1, "message": "Wrap up current experiment."},
  {"kind": "reset_leg", "agent": 2, "reason": "Stuck on dead-end branch."},
  {"kind": "stop_run", "reason": "Target threshold reached."}
]}
```

## Worker Commands (`submit`, `results`) and Local Judge Testing

Workers receive `submit` and `results` on `PATH` plus `$SMENOS_RUN`,
`$SMENOS_AGENT`, `PACKAGE`, `$SMENOS_SESSION`, and (when not `"blind"`)
`$SMENOS_BATON`. Test a package judge locally inside its configured sandbox
before launching a swarm:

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
specific manifest role. When `--model` is supplied (requires `"bwrap"`, with
optional `--api-base <url>`), `smenos` starts a temporary host-authenticated
`$SMENOS_PROXY_SOCKET` listener (capped at `$5` safety budget) and exports
`$SMENOS_JUDGE_MODEL` and `$SMENOS_JUDGE_PROVIDER`. Dispatch on
`$SMENOS_JUDGE_PROVIDER` over `http.client.HTTPConnection` + `socket.AF_UNIX`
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
