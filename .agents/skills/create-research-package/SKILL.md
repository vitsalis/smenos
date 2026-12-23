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
| 1D optimization | `{"kind": "single-direction", "direction": "lower"\|"higher", "min_delta"?: <num >= 0>}` | `<run>/record/` (`record.json` `{"id", "measure"}` + winning files; host-only when `relay` is active) | `min_delta` (default `0`) rejects sub-threshold jitter (`\|measure - held\| > min_delta`); `"record.json"` is reserved in submissions. With `relay` active, `<run>/record/` is omitted from `"bwrap"` agent sandboxes and `work/` is seeded from the winning files with the measure noted in `task.md`. |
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
   `judge_spend` separately from worker `budget_dollars`.
3. **Serial commit-lane `recheck`**: Required whenever `judge_concurrency > 1`
   with `"mount_results": true`. Dirty `valid` or `"scientific"` `invalid`
   verdicts run `recheck.command` serially in arrival order with read-only
   `$SMENOS_JUDGMENT` (`spend_dollars` stripped) and `$SMENOS_COMMIT_DELTA` to
   reconcile concurrent `dedup_key` collisions or `withdraws` targets.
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
| `leg_cap_warning_percent` | `0` | Percentage (`0..=99`) of `leg_budget_dollars` or `context_window_tokens` at which a one-time wrap-up warning arrives (`0` disables). |
| `plateau_threshold` | `80` | Minimum `plateau_score` (`1..=100`) required for a Two-Gate `"RESET"` verdict to reset the leg. |
| `min_tool_calls` | `8` | Minimum `bash` tool calls (`>= 1`) in the current leg before qualitative referee checks run. |
| `referee_interval_seconds` | `720` | Wall-clock interval (`>= 1`) after which new tool calls trigger a referee check without `+5%` context growth. |
| `referee_reasoning_effort` | `"medium"` | Reasoning effort used for stateless host referee and stretch-target calls. |
| `stretch_targets` | `false` | `single-direction` only: injects a rotated `tight`/`medium`/`bold` numeric target into `task.md` on leg 2+ once a valid record exists. |
| `hint_first_leg` | `false` | Requires `"stretch_targets": true`: also injects a stretch target on leg 1 when `<package>/record/` seeds a valid record. |

- **Sizing and confinement**: Keep `"sandbox": "bwrap"` (default), set
  `"agent_memory_bytes": 2147483648`, and keep `"max_pending_per_agent": 1`. On
  slow LLM-judged packages, size `leg_budget_dollars` above twice the worker
  spend accumulated during one judge turnaround so legs stay alive to repair
  `"scientific"` rejections.
- **Credential isolation**: Manage named accounts with
  `smenos auth login <openai|anthropic|openrouter> [--account <name>]`
  (`~/.config/smenos/accounts/<account>/auth.json`, mode `0600` inside a `0700`
  directory) and shard worker roles and `judge_proxy` endpoints onto distinct
  `account` names (`account` and `auth_file` are mutually exclusive). Switching
  `provider` on a role requires `model` while `api_base`, `account`, and
  `"anthropic"` `max_output_tokens` (`32768`) default from the role's provider
  unless explicitly set.
- **Verification before scaling**: Smoke-test 1 agent on every new package,
  provider, and `judge_proxy` endpoint, inspect `smenos status <run> --json`
  after a short pilot part, and scale or steer with `smenos continue`,
  `smenos extend`, `smenos modify`, or `smenos replace`.
