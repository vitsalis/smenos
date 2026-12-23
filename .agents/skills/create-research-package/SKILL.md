---
name: create-research-package
description: Create a smenos research package, tagged judge, and relay config.
---

# Creating a Research Package for smenos

Use this skill when authoring a problem package (`problem.md`, `judge.json`,
`judge/`, optional `record/`) and a run configuration (`config.json`) for
`smenos` (see `README.md`, `docs/packages.md`, `docs/configuration.md`, and
`docs/security.md`). You can scaffold a starter layout with
`smenos init-package <dir>` (`--objective single-direction`,
`pareto-frontier`, or `catalog`).

## 1. Separate Problem Contract (`problem.md`) from Worker Roles

Keep `problem.md` to the formal problem contract:

- Formal problem statement, validity constraints, and starting baseline
  (`record/`).
- Objective metrics, domain bounds, and tie-breaking rules.
- Submission file contract and `withdraws` superseding or refutation rules
  (including how submissions cite active entries in `record/`, `frontier/`, or
  `catalog/`).

Keep behavioral prose minimal:

- Clean-artifact `relay` leg resets and read-only objective baton directories
  (`record/`, `frontier/`, `catalog/`) coordinate agents through verified
  artifacts rather than shared scratchpads.
- Omit `operating_principle` unless the package requires a short,
  domain-neutral rigor invariant. Avoid algorithm examples in
  `operating_principle` or role briefs so exploration does not anchor on the
  first approach named.
- Use brief-less worker `roles` slots to vary `provider`, `account`, `model`,
  `reasoning_effort`, and `prices` across model families, adding a `brief` only
  when a package requires functional role asymmetry.

## 2. Choose a Tagged `judge.json` Objective and Bound Every Axis

| Problem shape | Tagged `objective` in `judge.json` | Read-only baton directory | Guidelines |
|---|---|---|---|
| 1D optimization | `{"kind": "single-direction", "direction": "lower"\|"higher", "min_delta"?: <num >= 0>}` | `<run>/record/` (`record.json` `{"id", "measure"}` + winning files) | `min_delta` (default `0`) rejects sub-threshold jitter (`\|measure - held\| > min_delta`); `"record.json"` is reserved in submissions. With `relay` active, `<run>/record/` stays mounted read-only (unless `"isolated": true`) and `work/` is seeded from the winning files with the measure noted in `task.md`. |
| Multi-tradeoff frontier | `{"kind": "pareto-frontier", "metrics": {...}, "epsilon"?: {...}, "max_entries"?: <int >= 1>}` | `<run>/frontier/` (`frontier.json` `[{"id", "metrics"}]` + `<id>/` dirs) | Keep to 2-3 bounded axes. Per-metric `epsilon` filters micro-tweak jitter; `max_entries` thins via normalized L1 NSGA-II crowding distance while protecting per-metric extremes. |
| Multi-finding discovery | `{"kind": "catalog"}` | `<run>/catalog/` (`catalog.json` `[{"id", "dedup_key", "tags"?}]` + `<id>/` dirs) | Accumulates distinct valid findings by canonical `dedup_key` and supports superseding or falsification via `withdraws`. |

- **Strict improvement on `min_delta`**: Record updates require
  `|measure - held| > min_delta`, so integer measures where 1-unit improvements
  matter should set `min_delta` to `0` (or `0.5`), not `1.0`.
- **Mechanical domain bounds**: Reject out-of-domain inputs in `preflight`
  before invoking any LLM judge, and test valid baselines, boundary inputs, and
  gaming attempts against the judge before launching a swarm.
- **Baton metadata omits judge prose**: `record.json`, `frontier.json`, and
  `catalog.json` intentionally omit `notes`, `agent`, and timestamps so judge
  commentary does not anchor sibling agents.

## 3. Build a Tiered, Sandboxed Judge (`preflight`, `command`, `recheck`)

Run judges under `"sandbox": "bwrap"` (`--unshare-pid`, `--unshare-net`,
`--clearenv`) with optional `"mount_results": true` (`$SMENOS_RESULTS=/results`)
and host-authenticated model endpoints via `judge_proxy` in `config.json`:

```json
{
  "sandbox": "bwrap",
  "mount_results": true,
  "preflight": {
    "command": "python3 \"$PACKAGE/judge/preflight.py\"",
    "time_limit_seconds": 30,
    "memory_bytes": 1073741824
  },
  "command": "python3 \"$PACKAGE/judge/judge.py\"",
  "recheck": {
    "command": "python3 \"$PACKAGE/judge/recheck.py\"",
    "time_limit_seconds": 60,
    "memory_bytes": 1073741824
  },
  "objective": { "kind": "catalog" },
  "time_limit_seconds": 300,
  "memory_bytes": 2147483648
}
```

1. **Deterministic `preflight`**: Runs asynchronously outside
   `judge_concurrency` with `$SMENOS_PREFLIGHT=1`, `--unshare-net`, a read-only
   staged submission workdir, writable `/tmp` and `HOME`, and no `judge_proxy`
   sockets. Share one validation schema between `problem.md`, an agent-callable
   helper in `/package/` (outside masked `/package/judge`), and `preflight`.
   Non-zero exit settles immediately as `invalid` (`"preflight"`) without using
   a judge slot.
2. **Tool-enabled `command`**: Connects to host-authenticated model endpoints
   over `/run/smenos-proxy/<name>.sock` (`$SMENOS_PROXY_SOCKET_<UPPER_NAME>`,
   `$SMENOS_PROXY_SOCKETS`, and `$SMENOS_PROXY_SOCKET` when a single endpoint
   or `"default"` is configured) so credentials never enter `bwrap`. Report
   optional `"spend_dollars"` on verdict JSON lines so `smenos status` tracks
   `judge_spend` separately from worker `budget_dollars`. The host proxy
   streams responses with `Transfer-Encoding: chunked`, so use a chunked-safe
   HTTP client over `AF_UNIX` rather than raw socket splitting:

   ```python
   import http.client, json, os, socket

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
       body=json.dumps({"model": "gpt-5.4", "input": "Score submission."}),
       headers={"Content-Type": "application/json"},
   )
   data = json.loads(conn.getresponse().read().decode("utf-8"))
   ```
3. **Serial commit-lane `recheck`**: Required whenever `judge_concurrency > 1`
   with `"mount_results": true`. Dirty `valid` verdicts run `recheck.command`
   serially in arrival order with read-only `$SMENOS_JUDGMENT` (`spend_dollars`
   stripped) and `$SMENOS_COMMIT_DELTA` to reconcile concurrent `dedup_key`
   collisions or `withdraws` targets.
4. **Usage-limit exit status `3`**: Exit with exact status `3` only on
   confirmed model quota or usage-limit responses so the submission stays
   pending (`judge_usage_limit`), and settle remaining pending queues later
   with `smenos drain <run>`.

## 4. Seed the Starting Baseline (`record/`)

- Place an optional starting baseline in `<package>/record/` using regular
  files only (at least one file; `"record.json"` is reserved on
  `single-direction` packages).
- `smenos run` judges `<package>/record/` as `result 0` before launching any
  agent.

## 5. Configure `config.json`, `relay`, and Mixed-Model `roles`

Initialize a run with `smenos init <run> --package <dir>` and optionally enable
`relay` in `config.json` to divide each agent's run into clean-workspace legs
supervised by the host Two-Gate Referee:

| Key of `relay` | Default | Meaning |
|---|---|---|
| `leg_budget_dollars` | required | Maximum worker spend per leg (`> 0`); reaching it resets the leg (`"leg_budget"`). |
| `plateau_threshold` | `80` | Minimum `plateau_score` (`1..=100`) required for a Two-Gate `"RESET"` verdict to reset the leg. |
| `min_tool_calls` | `8` | Minimum `bash` tool calls (`>= 1`) in the current leg before qualitative referee checks run. |
| `referee_interval_seconds` | `720` | Wall-clock interval (`>= 1`) between periodic referee checks when new tool calls have occurred. |
| `referee_reasoning_effort` | `"medium"` | Reasoning effort used for stateless host referee calls. |

- **Sizing and confinement**: Keep `"sandbox": "bwrap"` (default) and set
  `"agent_memory_bytes": 2147483648`. On slow LLM-judged packages, size
  `leg_budget_dollars` above twice the worker spend accumulated during one judge
  turnaround so legs stay alive to repair `"rejected"` verdicts.
- **Credential isolation**: Manage named accounts with
  `smenos auth login <openai|anthropic|openrouter> [--account <name>]`
  (`~/.config/smenos/accounts/<account>/auth.json`, mode `0600` inside a `0700`
  directory) and shard worker roles and `judge_proxy` endpoints onto distinct
  `account` names (`account` and `auth_file` are mutually exclusive). Switching
  `provider` on a role requires `model` while `api_base`, `account`, and
  `"anthropic"` `max_output_tokens` (`32768`) default from the role's provider
  unless explicitly set.
- **Verification before scaling**: Validate `preflight` and `command` inside
  `bwrap` first with `smenos test-judge <package> [<submission-dir>]` (adding
  `--proxy <name>=<provider>[:<account>]` and `--json` as needed; omitting
  `<submission-dir>` tests `<package>/record/`). Then smoke-test 1 agent on
  every new package, provider, and `judge_proxy` endpoint, inspect
  `smenos status <run> --json` and `smenos results <run>` after a short pilot
  part, and scale or steer with `smenos continue`, `smenos extend`,
  `smenos modify`, or `smenos replace`.
