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

## 1. Keep the Package Portable and Fail-Closed

Keep `manifest.json` and `brief.md` strictly to the intrinsic problem (zero
model names, credential accounts, API URLs, or dollar figures):

- **`brief.md` and `roles/<role>.md`**: Define the formal problem contract,
  validity constraints, metric definitions, and submission files. Avoid naming
  specific heuristic algorithms so workers do not anchor prematurely, and set
  ambitious structural milestone targets rather than incremental micro-tweaks.
- **Allowlist directories**: Put read-only reference files, prior-art baselines,
  and simulators in `public/` (mounted at `/package`), editable starter files
  or pre-built target repositories in `workspace/` (layered under `work/` via
  automatic `bwrap --overlay` detection with regular-file copy fallback), an
  optional initial candidate in `baseline/` (judged as `submission_id: 0`;
  `record.json` and `rejected.json` are reserved on `single-direction`), and
  hidden grading code/seeds in `judge/` (never mounted in workers).

## 2. Choose Objective, Baton Visibility, and Referee

| Problem shape | `objective` in `manifest.json` | Recommended `roles` & `baton` | Referee & leg budget policy |
|---|---|---|---|
| 1D optimization | `{"kind": "single-direction", "direction": "lower"\|"higher", "min_delta"?: <num>}` | `{"solver": "seed", "explorer": "blind"}` (`75% seed / 25% blind`) | `"plateau"` (`check_every_turns: 20-25`) with tight `$10-$15` `leg_dollars` so stalled approaches reset fast onto the winning `record/` code. |
| Multi-tradeoff frontier | `{"kind": "pareto-frontier", "metrics": {"m": {"direction": ..., "min_delta"?: ...}}, "max_entries"?: <int>}` | `{"solver": "seed", "explorer": "blind"}` | Bound 2-3 axes with per-metric `min_delta` and `max_entries` crowding thinning. |
| Security / bug hunting | `{"kind": "catalog", "rank"?: {"direction": "higher", "min_delta"?: ...}}` | `{"hunter": "blind", "escalator": "observe"}` (`50/50`) | Give `"blind"` catalog hunters full-context single-leg `leg_dollars` (`context_window_tokens` maxed) to eliminate cross-leg self-duplication; give `"observe"` slots `"plateau"` resets and `<baton>/rejected.json`. |
| Open-ended theory | `{"kind": "catalog", "rank"?: {"direction": "higher", "min_delta"?: ...}}` | `{"builder": "blind", "prover": "observe"}` (`50/50`) | `"blind"` builders explore unanchored by negative barrier theorems while `"observe"` provers/breakers audit and supersede active `/baton` entries. |

## 3. Enforce Anti-Gaming and Baton Legibility in One Judge Executable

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
    "rank": { "direction": "higher", "min_delta": 1.0 }
  },
  "judge": {
    "command": "python3 \"$PACKAGE/judge/judge.py\"",
    "concurrency": 2,
    "sandbox": "bwrap",
    "time_limit_seconds": 300,
    "memory_bytes": 2147483648
  },
  "referee": {
    "kind": "plateau",
    "check_every_turns": 25
  }
}
```

1. **Deterministic `$0` gate first inside `judge.py`**: Read `JudgeInput` JSON
   from `stdin` (`submission_id`, `agent`, `role`, `leg`), inspect files in
   `$SMENOS_SUBMISSION` (and the immutable point-in-time baton snapshot in
   `$SMENOS_BATON`), and reject malformed, out-of-envelope, or prior-art
   candidates at `$0` before making any LLM call:
   `{"status": "invalid", "code": "out_of_envelope", "feedback": "..."}`.
2. **Domain anti-gaming invariants**:
   - *Open-ended research (`catalog`)*: Enforce (a) a **closed finite milestone
     key table** derived from problem parameters before launch (rejecting
     invented `lemma:*` keys at `$0`), (b) a **full-scope gate** rejecting
     strawman sub-cases or micro-lemmas, and (c) **objective-obstruction
     equivalence** requiring impossibility claims to block the target goal at
     matching cost rather than merely ruling out one proof template.
   - *Code & kernel optimization (`single-direction` / `pareto-frontier`)*:
     Enforce an **AST baton-legibility gate** rejecting compressed/encoded blobs
     (`zlib`, `base64`, `marshal`, `pickle`, oversized frozen schedule literals)
     so every `"seed"` relay leg inherits readable, modifiable algorithms
     rather than an opaque frozen schedule.
   - *Security auditing (`catalog`)*: Require deterministic PoC reproduction
     inside the target harness before LLM triage/dedup, and allow `withdraws`
     only when escalating an active finding to a strictly higher-impact chain.
3. **Host-metered LLM verification (`$SMENOS_PROXY_SOCKET`)**: When
   `config.json` sets `judge_model` and `judge_budget_dollars`, `smenos` exports
   `$SMENOS_JUDGE_MODEL` and `$SMENOS_JUDGE_PROVIDER`; connect over
   `socket.AF_UNIX` using `http.client.HTTPConnection` (chunked-safe, passing
   `"model": os.environ["SMENOS_JUDGE_MODEL"]`), write scratch files to `/tmp`
   (`/submission` is read-only under `"bwrap"`), and never emit `spend_dollars`
   on `stdout`.

## 4. Bind Models, Headroom, and Budgets in `config.json` and Verify

```json
{
  "package": "../../my-problem",
  "provider": "anthropic",
  "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 },
  "agent_memory_bytes": 4294967296,
  "agents": [
    { "role": "builder", "model": "claude-opus-4-6", "count": 2, "leg_dollars": 25.0 },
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

Give workers generous RAM (`2-4 GiB` `agent_memory_bytes`) and unthrottled
`max_output_tokens`, specify `judge_model.provider` explicitly whenever mixed
providers are used, and run `smenos check <run>` plus `smenos test-judge
<package> <fixture-dir>` (against valid baselines and adversarial gaming
fixtures) before launching `smenos run <run>`.
