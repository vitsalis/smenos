# Problem Packages and Judges

A problem package is a read-only directory defining the formal task given to
workers and the executable judge that validates and scores their submissions.
Scaffold a starter package with `smenos init-package <dir>` (passing
`--objective single-direction`, `pareto-frontier`, or `catalog`).

## Package Directory Structure

| Entry | Required | Visibility under `"bwrap"` | Purpose |
|---|---|---|---|
| `problem.md` | yes | Agent (`ro`) & Judge (`ro`) | Formal problem statement, domain constraints, submission file contract, and `withdraws` rules, embedded into every worker's `task.md`. |
| `judge.json` | yes | Judge only (masked with `/dev/null` in agents) | Judge stages, resource caps, sandbox mode, and tagged `objective` specification. Unknown keys are refused. |
| `judge/` | optional | Judge only (masked with `ro` tmpfs in agents) | Judge executables, private test suites, and scoring scripts. Must contain no symlinks resolving outside `judge/` and no hardlinks shared outside `judge/`. |
| `record/` | optional | Agent via initial baton & Judge | Starting baseline containing one or more regular files (`record.json` is reserved on `single-direction`), judged as `result 0` before workers start. |
| Other files/dirs | optional | Agent (`ro` at `/package/...`) & Judge (`ro`) | Public datasets, starter code, or shared schema validators callable by both workers and `preflight`. |

## `judge.json` Schema

```json
{
  "sandbox": "bwrap",
  "mount_results": true,
  "preflight": {
    "command": "python3 \"$PACKAGE/judge/preflight.py\"",
    "time_limit_seconds": 20,
    "memory_bytes": 536870912
  },
  "command": "python3 \"$PACKAGE/judge/judge.py\"",
  "recheck": {
    "command": "python3 \"$PACKAGE/judge/recheck.py\"",
    "time_limit_seconds": 30,
    "memory_bytes": 536870912
  },
  "objective": {
    "kind": "single-direction",
    "direction": "higher",
    "min_delta": 0.0
  },
  "time_limit_seconds": 120,
  "memory_bytes": 2147483648
}
```

| Key of `judge.json` | Default | Meaning |
|---|---|---|
| `command` | required | Non-empty shell command executed with `/bin/sh` (`"bwrap"`) or `sh` (`"none"`) in a fresh writable copy of one submission's files. |
| `sandbox` | `"bwrap"` | `"bwrap"` runs stages inside `bubblewrap` (`--unshare-pid`, `--unshare-net`, `--clearenv`); `"none"` runs stages with host user access. |
| `mount_results` | `false` | Requires `"sandbox": "bwrap"`. Mounts `<run>/results` read-only at `/results` (`$SMENOS_RESULTS=/results`, holding `<author>/<id>/` files and `<author>/<id>.json` metadata where `<author>` is `"package"` or `"1".."<agents>"`). Requires `recheck` whenever `judge_concurrency > 1`. |
| `preflight` | none | Optional `{ "command", "time_limit_seconds", "memory_bytes" }` fast deterministic check run outside `judge_concurrency`. |
| `recheck` | none | Optional `{ "command", "time_limit_seconds", "memory_bytes" }` serial commit-lane check run when concurrent commits land during `command`. |
| `objective` | required | Tagged objective object: `single-direction`, `pareto-frontier`, or `catalog` (see [Objectives and Baton Directories](#objectives-and-baton-directories)). |
| `time_limit_seconds` | required | Per-submission `command` wall-clock timeout in seconds (`> 0`); exceeding it kills the stage and settles as `invalid` (`"judge_timeout"`). |
| `memory_bytes` | required | Per-submission `command` memory cap in bytes (`> 0`) enforced via `systemd-run --user --scope` (`MemoryMax`, `MemorySwapMax=0`, `OOMPolicy=kill`). |

## Objectives and Baton Directories

Every objective maintains a host baton directory in `<run>/`. Unless
`config.json` sets `"isolated": true`, the baton directory is bind-mounted
read-only into `"bwrap"` worker sandboxes so agents inspect verified artifacts
directly. Baton index files (`record.json`, `frontier.json`, `catalog.json`)
omit judge `notes`, `agent`, and timestamps so judge commentary does not bias
sibling agents.

### 1. `single-direction` (`<run>/record/`)

```json
{ "kind": "single-direction", "direction": "higher", "min_delta": 0.0 }
```

- `direction`: `"higher"` or `"lower"`.
- `min_delta`: Optional finite threshold (`>= 0`, default `0`). Once a record is
  held, a new valid submission replaces it only when it improves in `direction`
  by strictly more than `min_delta` (`|measure - held| > min_delta`).
- Baton layout: `<run>/record/` holds the winning submission's files plus
  `record.json` (`{"id": <u64>, "measure": <f64>}`). Submissions and
  `<package>/record/` on `single-direction` packages may not include a file
  named `record.json`. When all active valid results are withdrawn, `record/` is
  cleared or falls back to the best remaining non-withdrawn valid result.

### 2. `pareto-frontier` (`<run>/frontier/`)

```json
{
  "kind": "pareto-frontier",
  "metrics": { "accuracy": "higher", "latency_ms": "lower" },
  "epsilon": { "accuracy": 0.001, "latency_ms": 0.5 },
  "max_entries": 16
}
```

- `metrics`: Non-empty map of metric names (non-empty, not `"-"`, no whitespace,
  control characters, `=`, or `,`) to `"higher"` or `"lower"`.
- `epsilon`: Optional map of finite `>= 0` tolerances for keys declared in
  `metrics`. An incoming valid submission must surpass existing frontier points
  beyond `epsilon` on at least one axis without being dominated.
- `max_entries`: Optional integer (`>= 1`). When active non-dominated points
  exceed `max_entries`, `smenos` thins the set using normalized L1 NSGA-II
  crowding distance while preserving per-metric extreme points.
- Baton layout: `<run>/frontier/frontier.json` (`[{"id": <u64>, "metrics":
  {...}}, ...]`) and `<run>/frontier/<id>/` subdirectories containing each
  active frontier point's files.

### 3. `catalog` (`<run>/catalog/`)

```json
{ "kind": "catalog" }
```

- Accumulates distinct valid findings keyed by canonical `dedup_key` (non-empty,
  not `"-"`, and containing no whitespace anywhere or control characters) with
  optional string `tags` (`{ "<key>": "<value>" }`, where keys and values are
  non-empty, not `"-"`, and contain no whitespace, control characters, `=`, or
  `,`).
- If an incoming valid submission emits a `dedup_key` already held by an active
  valid result (and does not withdraw that result via `withdraws`), `smenos`
  settles the incoming submission as `invalid` with `"failure_reason":
  "duplicate_key"`.
- Baton layout: `<run>/catalog/catalog.json` (`[{"id": <u64>, "dedup_key":
  "...", "tags"?: {...}}, ...]`) and `<run>/catalog/<id>/` subdirectories.

## Tiered Judge Stages and Environment Variables

1. **`preflight` (optional)**: Runs asynchronously as soon as files are staged,
   outside `judge_concurrency`, with `$SMENOS_PREFLIGHT=1`, `--unshare-net`, a
   read-only staged submission directory, private writable `/tmp` and `HOME`,
   and zero `judge_proxy` sockets. Exit `0` enqueues the submission for
   `command`. Any non-zero exit or OOM kill settles immediately as `invalid`
   (`"preflight"`, extracting `"notes"` if the last stdout line is a JSON
   object with a string `notes` field, otherwise capturing stderr/stdout tail);
   exceeding `preflight.time_limit_seconds` settles as `invalid`
   (`"judge_timeout"`).
2. **`command`**: Runs up to `judge_concurrency` submissions in parallel inside
   a fresh writable copy of the submitted files, with optional `judge_proxy`
   sockets and `/results`.
3. **`recheck` (optional)**: Serial commit-lane stage executed in arrival order
   only when `command` returns a `"valid": true` verdict *and* at least one
   other commit or withdrawal landed while `command` was running. `recheck` runs
   in its own writable copy of the submitted files with read-only
   `$SMENOS_JUDGMENT` and `$SMENOS_COMMIT_DELTA`, emitting the final judgment
   JSON line on stdout.

| Environment variable | Stages where set | Value |
|---|---|---|
| `PACKAGE` | `preflight`, `command`, `recheck` | `/package` under `"bwrap"`, or host canonical package path under `"none"`. |
| `SMENOS_SUBMISSION` | `preflight`, `command`, `recheck` | Integer submission number (`0` for `<package>/record/`, `1+` for worker submissions). |
| `SMENOS_PREFLIGHT` | `preflight` only | `"1"`. Unset in `command` and `recheck`. |
| `SMENOS_RESULTS` | `preflight`, `command`, `recheck` under `"bwrap"` with `"mount_results": true`; `command`, `recheck` only under `"none"` | `/results` under `"bwrap"` when `"mount_results": true`; `<run>/results` (or `<scratch>/results` in `smenos test-judge`) in `command` and `recheck` under `"none"` (never set in `preflight` under `"sandbox": "none"`). Contains `<author>/<id>/` submission files and `<author>/<id>.json` judgment metadata (`<author>` is `"package"` for `0` from `<package>/record/`, or `"1".."<agents>"` for worker submissions). |
| `SMENOS_RUN` | `command`, `recheck` (`"none"` only) | Host `<run>` directory path; never set under `"bwrap"` or in `preflight`. |
| `SMENOS_PROXY_SOCKET_<NAME>` | `command`, `recheck` (`"bwrap"` with `judge_proxy`) | `/run/smenos-proxy/<name>.sock` for each configured `judge_proxy` endpoint (`-` mapped to `_` and uppercased). |
| `SMENOS_PROXY_SOCKETS` | `command`, `recheck` (`"bwrap"` with `judge_proxy`) | JSON object mapping endpoint names to `/run/smenos-proxy/<name>.sock`. |
| `SMENOS_PROXY_SOCKET` | `command`, `recheck` (`"bwrap"` with `judge_proxy`) | Default socket path when `judge_proxy` has 1 endpoint or an endpoint named `"default"`. |
| `SMENOS_JUDGMENT` | `recheck` only | Read-only JSON file (`/run/smenos-recheck/judgment.json` under `"bwrap"`) holding `command`'s parsed verdict with `spend_dollars` stripped. |
| `SMENOS_COMMIT_DELTA` | `recheck` only | Read-only JSON file (`/run/smenos-recheck/delta.json` under `"bwrap"`) holding `{ "snapshot_version", "current_version", "committed": [...], "withdrawn": [{"number", "withdrawn_by"}] }`. |

## Verdict JSON Schema, Spend, and Withdrawals

The last non-blank line printed to `command`'s (or `recheck`'s) standard output
must be a single JSON object (unknown fields or `notes` containing a NUL byte
`\u0000` settle as `"judge_error"`):

| Exit / Last stdout line | Settled verdict & `failure_reason` |
|---|---|
| Exit `0`, `{"valid": true, "measure": 17.4, "notes"?: "..."}` | `valid` on `single-direction` (`measure` must be finite). |
| Exit `0`, `{"valid": true, "metrics": {"a": 1.2, "b": 3.4}, "notes"?: "..."}` | `valid` on `pareto-frontier` (exact keys of `objective.metrics`, all finite). |
| Exit `0`, `{"valid": true, "dedup_key": "k", "tags"?: {"s": "v"}, "notes"?: "..."}` | `valid` on `catalog` (or `invalid` / `"duplicate_key"` if `dedup_key` is active). |
| Exit `0`, `{"valid": false, "failure_reason"?: "...", "notes": "..."}` | `invalid` with `"rejected"` (default), `"invalid_submission"`, or `"judge_refusal"`. |
| Exit `3` (from `command` or `recheck`) | Provider usage limit: submission remains pending and the run stops with `judge_usage_limit`. |
| Any other non-zero exit, OOM kill, empty stdout, malformed JSON, or NUL byte in `notes` | `invalid` with `"failure_reason": "judge_error"`. |
| Stage exceeds `time_limit_seconds` | Process group and systemd scope killed; `invalid` with `"failure_reason": "judge_timeout"`. |

### Judge Spend (`spend_dollars`)

Any `command` or `recheck` judgment JSON may include `"spend_dollars": <finite
number >= 0>`. `$SMENOS_JUDGMENT` omits `spend_dollars` so pass-through
`recheck` scripts that echo `$SMENOS_JUDGMENT` never double-count; `smenos` sums
`command` and `recheck` spend automatically, logs `judge_spend_dollars`, and
reports total `judge_spend` separately from worker `budget_dollars` in
`smenos status`.

### Superseding Results (`withdraws`)

A `"valid": true` verdict may include `"withdraws": [<id>, ...]`:

- Each entry must name a distinct earlier result ID (`0` included for
  `<package>/record/`) that is currently `valid`. Naming a non-existent,
  already-withdrawn, invalid, or duplicate ID settles the incoming submission as
  `invalid` (`"invalid_withdrawal"`). Setting non-empty `withdraws` on any
  `"valid": false` verdict settles as `"judge_error"`.
- Withdrawn entries are marked `withdrawn` (`withdrawn_by: <new_id>`) and
  removed from `record/`, `frontier/`, or `catalog/`. On `catalog` packages,
  `withdraws` apply before checking `dedup_key`, allowing a submission to
  supersede an active finding under the same `dedup_key`.

## Worker Queue Commands (`submit`, `results`)

`smenos` places two helper commands on `PATH` (via `<run>/bin/`) inside every
worker's `work/` directory, scoped strictly to the current `(agent, leg)`:

- `submit <file>...`: Stages one or more regular, single-link files (single file
  names without `/`, `..`, or control characters) into `<run>/submit/<agent>/`,
  from which the host moves requests into `<run>/submit-work/` for verification.
  Each `(agent, leg)` holds at most `1` unstarted queued submission; submitting
  while one is already queued automatically retracts the earlier unstarted
  submission (`replaced_by`).
- `results`: Prints settled judgments belonging to the current `(agent, leg)`,
  including judge `notes` and `failure_reason`. From the host, run
  `smenos results <run> [--valid | --invalid | --id <n> | --json]` to inspect
  all settled and pending submissions across agents, including full multi-line
  `notes` and submitted files.

Workers also receive `$SMENOS_RUN`, `$SMENOS_AGENT`, `PACKAGE`, and
`$SMENOS_SESSION` (pointing to `agents/<n>/`); files dropped into
`$SMENOS_SESSION/inbox` arrive as user messages before the next turn.

## Testing a Judge Locally (`smenos test-judge`)

Test `preflight` and `command` under the package's configured sandbox before
starting a swarm:

```sh
smenos test-judge <package> [<submission-dir>] \
  [--proxy <name>=<provider>[:<account>]] [--json]
```

- When `<submission-dir>` is omitted, `smenos test-judge` judges
  `<package>/record/`.
- Validates `problem.md`, `judge.json`, `judge/` symlink and hardlink rules,
  and regular submission files (`record.json` is rejected on `single-direction`
  packages).
- Runs `preflight` (if configured, with no proxy sockets) and `command` inside
  the configured sandbox (`"bwrap"` by default) using a temporary scratch
  directory outside `/tmp` that is removed on exit.
- Repeatable `--proxy <name>=<provider>[:<account>]` flags (`<provider>` accepts
  `openai` or `openai-responses`, `anthropic`, or `openrouter`) start temporary
  host `judge_proxy` Unix sockets using signed-in accounts under
  `~/.config/smenos/accounts/<account>/auth.json` (defaulting `<account>` from
  `<provider>`).
- Prints stage outcomes, scores, optional `spend_dollars`, and full untruncated
  `notes` (or JSON with `--json`). Exits `0` when the submission settles as
  `valid`, and `1` otherwise.

### Calling `judge_proxy` Over Unix Sockets in Python

The host proxy streams upstream responses using `Transfer-Encoding: chunked`.
Avoid raw `socket.recv()` splitting on `\r\n\r\n`, which leaves chunk-length
framing intact and triggers `JSONDecodeError`. Subclass
`http.client.HTTPConnection` over `socket.AF_UNIX` instead:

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


conn = UnixHTTPConnection(os.environ["SMENOS_PROXY_SOCKET"])
conn.request(
    "POST",
    "/responses",
    body=json.dumps({"model": "gpt-5.4", "input": "Score this submission."}),
    headers={"Content-Type": "application/json"},
)
resp = conn.getresponse()
data = json.loads(resp.read().decode("utf-8"))
```
