---
name: create-research-package
description: Create a smenos research package, tagged judge, and relay config.
---

# Creating a Research Package for smenos

Use this skill when authoring a portable package (`manifest.json`, `brief.md`,
optional `roles/<role>.md`, `public/`, `workspace/`, `baseline/`, `judge/`,
`referee/`) and a run configuration (`config.json`) for `smenos` (see
`README.md`, `docs/packages.md`, `docs/configuration.md`, and
`docs/security.md`). Scaffold a starter package with
`smenos init-package <dir>` and verify every package and run directory before
launch with `smenos check <package-or-run>`.

## 1. Keep the Package Portable, Leak-Free, and Path-Safe

Keep `manifest.json` and `brief.md` strictly to the intrinsic problem (zero
model names, credential accounts, API URLs, or dollar figures):

- **`brief.md` and `roles/<role>.md`**: Define the formal problem contract,
  validity constraints, metric definitions, and submission files. Avoid naming
  specific heuristic algorithms so workers do not anchor prematurely, and use
  neutral role names (`solver`, `explorer`, `hunter`, `prover`, `auditor`;
  avoid offensive role keys like `breaker` or `attacker` that trigger upstream
  model safety refusals).
- **Allowlist directories & `$PACKAGE` path asymmetry**: Put read-only
  reference files and simulators in `public/`, editable starter files in
  `workspace/`, an optional initial candidate in `baseline/`, and hidden
  grading code/seeds in `judge/` (never copy or hardlink private `judge/` files
  into `public/` or `workspace/`). Under `"bwrap"`, workers mount `public/` at
  `/package` (`$PACKAGE/foo.py`), whereas `judge.py` mounts the package root at
  `/package` (`$PACKAGE/public/foo.py`). For any shared Python helper in
  `public/`, probe both paths inside `judge.py` (`$PACKAGE/public` first, then
  `$PACKAGE`).

## 2. Choose Objective, Strict `min_delta`, Baton Visibility, and Referee

Record and frontier advancement checks strict inequality
(`|score - held| > min_delta`). For exact integer metrics (bins, steps,
cycles), set `min_delta: 0` (or `0.5`, never `1.0`, because `1.0` blocks `10`
to `9` 1-unit improvements while `0` already ignores `10` to `10` ties).

- **Never scalarize orthogonal multi-bottleneck targets into
  `single-direction`**: Avoid collapsing independent bottlenecks via weighted
  sums or Chebyshev distance-to-goal. Scalarizing discards off-diagonal
  building-block inventions, whereas `pareto-frontier` acts as a diversity
  archive preserving extreme stepping stones so `"observe"` builders can
  compose them across legs.
- **Size `pareto-frontier` `min_delta` coarsely and keep `max_entries`
  compact**: Set per-metric `min_delta` coarser than intra-family
  hyperparameter noise and keep `max_entries` compact (`10-12` rather than
  `25+`) so minor curve retunes stay off the active frontier (covered
  candidates settle as `valid` without replacing frontier points) and the
  archive fills with distinct mechanisms. To reject covered points at `$0`
  before an LLM call, add a pre-proxy check in `judge.py` against
  `$SMENOS_BATON/frontier.json`.
- **Scale `judge.concurrency` for large swarms with slow LLM judges**: Run
  roughly `1` judge worker per `4-5` agents (for example `6-8` for `30`
  agents), paired with `$0` preflight gates before any `$SMENOS_PROXY_SOCKET`
  call.

| Problem shape | `objective` in `manifest.json` | Recommended `roles` & `baton` | Referee & leg budget policy |
|---|---|---|---|
| 1D optimization | `{"kind": "single-direction", "direction": "lower"\|"higher", "min_delta"?: <num>}` | `{"solver": "seed", "explorer": "observe"}` | `"relay"` or scaffolded executable `referee/plateau.py` (`smenos init-package <dir> --referee plateau`) with `$10-$15` `leg_dollars` (`0` `min_delta` on exact integers). |
| Multi-bottleneck frontier | `{"kind": "pareto-frontier", "metrics": {"m": {"direction": ..., "min_delta"?: ...}}, "max_entries"?: 12}` | `{"builder": "observe", "explorer": "blind"}` or `{"solver": "seed", "explorer": "blind"}` | Coarse per-metric `min_delta` above tuning noise and compact `max_entries` (`10-12`) to preserve distinct stepping stones. |
| Security / bug hunting | `{"kind": "catalog", "rank"?: {"direction": "higher", "min_delta"?: ...}}` | `{"hunter": "blind", "auditor": "observe"}` (`50/50`) | Give `"blind"` hunters full-context single-leg `leg_dollars`; give `"observe"` slots executable `"slot"` resets (`"seed"` is forbidden on `catalog`). |
| Open-ended theory | `{"kind": "catalog", "rank"?: {"direction": "higher", "min_delta"?: ...}}` | `{"builder": "blind", "prover": "observe"}` (`50/50`) | `"blind"` builders explore unanchored while `"observe"` provers audit and supersede active `/baton` entries. |

## 3. Enforce `$0` Pre-Proxy Gates, Sandbox Isolation, and Multi-Provider Proxy

```json
{
  "roles": {
    "builder": "blind",
    "prover": "observe"
  },
  "requires": {
    "cpus": 1.0,
    "memory_bytes": 2147483648,
    "context_tokens": 200000
  },
  "objective": {
    "kind": "catalog",
    "rank": { "direction": "higher", "min_delta": 0.5 }
  },
  "judge": {
    "command": "python3 \"$PACKAGE/judge/judge.py\"",
    "concurrency": 2,
    "sandbox": "bwrap",
    "time_limit_seconds": 180,
    "memory_bytes": 2147483648
  },
  "referee": {
    "command": "python3 \"$PACKAGE/referee/plateau.py\"",
    "scope": "slot",
    "check_every_turns": 25,
    "sandbox": "bwrap",
    "time_limit_seconds": 60,
    "memory_bytes": 536870912
  }
}
```

1. **Deterministic `$0` gates BEFORE any `$SMENOS_PROXY_SOCKET` call**: Read
   `JudgeInput` JSON from `stdin`, inspect `$SMENOS_SUBMISSION` (read-only;
   write scratch files to `/tmp`) and `$SMENOS_BATON`, and reject at `$0`:
   - Malformed files, out-of-envelope values, or unlisted keys not in your
     closed finite milestone key table (`"code": "out_of_envelope"`).
   - On unranked `catalog`, any key already active in
     `$SMENOS_BATON/catalog.json` unless the submission withdraws/supersedes
     that entry (`"code": "duplicate_key"`), preventing wasted LLM judge spend.
   - On code optimization, compressed/encoded schedule blobs (`zlib`, `base64`,
     `marshal`, `pickle`, oversized literals) via an AST legibility gate.
2. **Isolate untrusted submitted code from `/package/judge`**: Inside the judge
   `bwrap` container, `/package/judge` is readable so `judge.py` can run. Never
   `import` or execute untrusted submitted code directly in the judge process
   where it could read `/package/judge` secret seeds! Run untrusted submission
   code inside a child `bwrap` that masks `/package/judge` with
   `--tmpfs /package/judge` (or `--tmpfs /package` binding only needed `/tmp`
   files) and `PYTHONDONTWRITEBYTECODE=1`.
3. **Provider-agnostic `$SMENOS_PROXY_SOCKET` client**: Use the
   `query_judge_proxy(prompt_text) -> str` helper in `docs/packages.md` so both
   request paths (`/messages`, `/responses` with list `input` + `"store":
   False`, `/chat/completions`) and response text extraction work uniformly
   across `"anthropic"`, `"openai-responses"`, and `"openrouter"`, catching
   `(http.client.IncompleteRead, OSError)` into `{"status": "retry"}` and never
   emitting `spend_dollars` on `stdout`.

## 4. Cover All Roles, Size Budgets, and Test Negative Fixtures

```json
{
  "package": "../../my-problem",
  "provider": "anthropic",
  "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 },
  "agent_memory_bytes": 4294967296,
  "agents": [
    { "role": "builder", "model": "claude-opus-4-6", "count": 2, "leg_dollars": 15.0 },
    { "role": "prover", "model": "claude-opus-4-6", "account": "anthropic-2", "count": 2, "leg_dollars": 12.0 }
  ],
  "judge_model": {
    "provider": "anthropic",
    "model": "claude-opus-4-6"
  },
  "judge_budget_dollars": 20.0,
  "minutes": 120,
  "budget_dollars": 120.0,
  "stall_dollars": 60.0
}
```

Ensure every role declared in `manifest.json` has at least one slot in
`config.json`, size `budget_dollars / agents >= 1.5 * leg_dollars` and
`stall_dollars >= agents * max(leg_dollars)`, set `judge.time_limit_seconds >=
120` and `judge.memory_bytes >= 2147483648` when using `judge_model`, and run
`smenos check <run>` plus `smenos test-judge <package> <fixture> [--expect
invalid] [--baton <dir>]` on valid, duplicate-key, and secret-probe fixtures.
