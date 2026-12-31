<h1 align="center">smenos</h1>

<p align="center">
  <strong>Durable, sandboxed multi-agent research swarms.</strong>
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> · <a href="docs/configuration.md">Configuration</a> · <a href="docs/packages.md">Packages</a> · <a href="docs/security.md">Security</a>
</p>

smenos runs multi-hour agent swarms on verifiable research and engineering
problems: optimizing algorithms and kernels, pushing Pareto performance
frontiers, discovering mathematical bounds and proofs, and auditing codebases
for security vulnerabilities. Agents from different model families work in
parallel against a formal problem package and an executable judge, storing
every turn, trace, submission, verdict, and baton update as plain files in the
run directory with no background daemon or external database.

The name comes from the Greek *σμῆνος* (a swarm of bees).

<p align="center"><img src="assets/mixed-models.svg" alt="Multi-model swarm, verifiability gate, and compounding cross-pollination" width="100%"></p>

## smenos is built around five ideas

1. [Minimal `bash`-only agents and file-based durability][idea-1]
2. [Artifact-mediated coordination and three objective batons][idea-2]
3. [Clean-artifact `relay` legs and steering][idea-3]
4. [The Judge as the verifiability and incentive boundary][idea-4]
5. [Zero-secret OS sandboxes and host auth proxy][idea-5]

[idea-1]: #1-minimal-bash-only-agents-and-file-based-durability
[idea-2]: #2-artifact-mediated-coordination-and-three-objective-batons
[idea-3]: #3-clean-artifact-relay-legs-and-steering
[idea-4]: #4-the-judge-as-the-verifiability-and-incentive-boundary
[idea-5]: #5-zero-secret-os-sandboxes-and-host-auth-proxy

### 1. Minimal `bash`-only agents and file-based durability

<p align="center"><img src="assets/worker-durability.svg" alt="Agent loop and append-only durable state" width="100%"></p>

Inspired by Microsoft Research's
[FreeHand](https://github.com/microsoft/FreeHand), each agent receives a
~200-word runtime prompt and a single `bash` tool. Editing files, compiling
code, running experiments, and submitting candidates all happen through
standard shell commands in the agent's private workspace.

Durable execution requires no external database: all state lives in crash-safe,
append-only JSONL event logs and per-agent transcripts on disk. Interrupted or
budget-capped runs replay deterministically and resume in place with
`smenos continue` or settle queued evaluations with `smenos drain`.

### 2. Artifact-mediated coordination and three objective batons

<p align="center"><img src="assets/objective-batons.svg" alt="Three objective baton modes: single-direction, pareto-frontier, and catalog" width="100%"></p>

Agents never share a mutable scratchpad or group chat. smenos omits a message
board on purpose: in our runs on open-ended research tasks, especially
Pareto-frontier problems, free-form agent discussion and unverified
intermediate results tended to anchor peers prematurely rather than help (an
empirical observation from a handful of workloads that merits deeper systematic
research).

Instead, each agent works in private and submits candidate files to the
package's **Judge**. Accepted submissions advance one of three shared,
read-only objective batons: `single-direction` (the best scalar score),
`pareto-frontier` (non-dominated multi-metric tradeoffs), or `catalog`
(distinct verified findings, with optional withdrawals to supersede or refute
earlier entries). Baton metadata omits judge commentary so prose never anchors
sibling agents.

### 3. Clean-artifact `relay` legs and steering

<p align="center"><img src="assets/relay-steering.svg" alt="Multi-hour relay waves with periodic steering and host Referee leg resets" width="100%"></p>

In long runs, an agent can spend hours defending a dead-end approach as its
context fills up. By default, the `"relay"` **Referee** monitors each agent's
context and leg budget (`"plateau"` adds discretionary transcript stall checks,
and packages can also supply a sandboxed custom referee command), resetting any
agent that stalls or reaches its per-leg cap, wiping its transcript and scratch
workspace clean, and (for `"seed"` roles) seeding the next leg strictly from
the latest verified baton files.

A run works in autonomous multi-hour waves: let the swarm explore for 1 to 2
hours, inspect accumulated results (via `smenos status`, or JSON output for a
coding agent), **steer** the swarm by redirecting focus briefs, swapping
models, or extending budget, and let the next wave run. A dedicated interactive
steering TUI is planned if there is demand.

### 4. The Judge as the verifiability and incentive boundary

<p align="center"><img src="assets/judge-pipeline.svg" alt="The Judge verification pipeline supporting single or multiple evaluators and three behavioral levers" width="100%"></p>

The **Judge** is the core design lever of a smenos package. Much like an
environment grader in reinforcement learning, it defines verifiability, governs
what every agent optimizes for, and guards against gaming or shortcut exploits.
Agents have no visibility into the judge implementation or its private test
assets. A Judge can run a single deterministic script or compose **multiple
judges** (for example, deterministic code checks paired with a cross-family
model panel), evaluated concurrently across parallel judge sandboxes. Further
work is planned on this component to align it with grader design practices from
the RL ecosystem.

Three Judge choices directly shape swarm behavior (see
[docs/packages.md](docs/packages.md)):

- **Verifiability and anti-gaming**: independent invariants, held-out test
  suites, or multi-model panels prevent agents from gaming proxy metrics or
  hardcoding expected outputs.
- **Cross-pollination granularity**: accepting verified intermediate lemmas,
  tighter bounds, or counterexamples into a `catalog` drives dense
  cross-pollination across agents, whereas accepting only complete end-to-end
  solutions keeps the baton strict and sparse.
- **Evaluation latency**: sub-second checks encourage tight submit-and-refine
  loops; multi-minute simulations or model panels push agents toward deeper
  local verification in their workspace and pair well with an optional fast
  pre-check stage so malformed candidates fail immediately.

| Judge design | Pipeline shape | Behavior incentivized |
|---|---|---|
| Exact numerical or formal verifier | Single deterministic judge (under 1s) | Rapid iterative search and optimization, with no gaming surface when invariants are complete. |
| Held-out test harness | Fast pre-check (compile, schema, public bounds) + isolated test suite | Thorough local testing before submitting; blocks hardcoded shortcut solutions. |
| Lemma and counterexample catalog | Deterministic check + model validity and novelty judge | Heavy cross-pollination: agents publish verified building blocks and refutations that peers recombine on subsequent turns. |
| Multi-judge cross-family panel | Fast pre-check + multiple model judges + serial commit check | Open-ended proof or security auditing where code checks alone cannot establish validity, reducing single-model blind spots. |

### 5. Zero-secret OS sandboxes and host auth proxy

<p align="center"><img src="assets/sandbox-proxy.svg" alt="Bubblewrap confinement and host credential proxy" width="100%"></p>

By default (`"sandbox": "os"`, or omitted), every agent and judge stage runs
inside an isolated OS sandbox: Bubblewrap (`"bwrap"`) with Linux user, process,
mount, and network namespaces plus cgroup v2 scopes on Linux, and zero-Mach
Seatbelt (`"seatbelt"`) `sandbox-exec` allowlists with sampled physical
footprint limits on macOS. The package's judge directory and configuration are
masked inside agent sandboxes after symlink and hardlink checks (see
[docs/security.md](docs/security.md)). Packages whose judges execute untrusted
submitted binaries inside a nested child sandbox run on Linux (or inside a
Linux Lima `vz` VM on macOS).

API keys and OAuth tokens stay on the host in permission-locked account files
and never enter any sandbox. Agents and model-backed judges talk through local
Unix sockets where the host supervisor pins the upstream provider URL and
attaches credentials.

## Run configuration

<p align="center"><img src="assets/run-config.svg" alt="Three composable smenos run topologies: homogeneous sprint, mixed models and focus briefs, and relay with multi-judge panel" width="100%"></p>

A run configuration can scale from a minimal single-model sprint to a
multi-family relay swarm with dedicated judge accounts. A run configuration can
customize (see [docs/configuration.md](docs/configuration.md)):

- **Mixed model families**: combine Anthropic, OpenAI (API key or ChatGPT
  OAuth), and OpenRouter agents in a single swarm (native Gemini and
  Antigravity support is planned).
- **Per-agent models and focus briefs**: pass a list under `agents` to mix
  models, reasoning effort, pricing, and optional focus briefs that inject
  domain context or a specific angle of attack without editing the package.
- **Named accounts and quota isolation**: bind agents and judges to separate
  saved accounts so a rate limit or exhausted subscription on one account
  pauses only those agents while the rest of the swarm continues.
- **Autonomous relay resets**: cap per-leg spend so the Referee resets stalled
  agents to a clean workspace seeded only from the verified baton.
- **Host-metered judge model and concurrency**: expose a dedicated,
  budget-capped `judge_model` socket to the Judge sandbox on its own account,
  and scale parallel evaluation slots (`judge.concurrency`).
- **Resource and isolation guardrails**: configure per-agent CPU and memory
  limits, shell command timeouts, optional host network access, or `"blind"`
  baton visibility (hiding the shared baton for unanchored exploration).

```jsonc
{
  // Global run target (relative to the run directory), wall-clock cap, and spend cap
  "package": "../../my-problem",
  "minutes": 120,
  "budget_dollars": 80,
  "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 },

  // Bind each agent group across package roles, model families, and named accounts
  "agents": [
    { "name": "opus-builder", "role": "builder", "provider": "anthropic", "model": "claude-opus-4-6" },
    {
      "name": "opus-prover", "role": "prover", "provider": "anthropic",
      "model": "claude-opus-4-6", "account": "anthropic-2", "leg_dollars": 8.0
    },
    {
      "name": "gpt-prover", "role": "prover", "provider": "openai-responses",
      "model": "gpt-5.4", "leg_dollars": 4.0,
      "prices": { "input": 2.5, "cached_input": 0.25, "output": 15.0 }
    },
    {
      "name": "glm", "provider": "openrouter",
      "model": "z-ai/glm-5", "prices": { "input": 0.5, "cached_input": 0.1, "output": 2.0 }
    },
    {
      "name": "deepseek", "provider": "openrouter",
      "model": "deepseek/deepseek-r1", "prices": { "input": 0.55, "cached_input": 0.14, "output": 2.19 }
    }
  ],

  // Cap per-leg spend and stop if $40 elapses without baton movement
  "leg_dollars": 6.0,
  "stall_dollars": 40.0,

  // Host-metered model and budget for an LLM-backed package judge
  "judge_model": {
    "provider": "anthropic",
    "model": "claude-opus-4-6",
    "account": "anthropic-judge"
  },
  "judge_budget_dollars": 16.0
}
```

## The CLI

<p align="center"><img src="assets/cli-workflow.svg" alt="The smenos CLI workflow from login and init to live status and steering" width="100%"></p>

smenos ships as one self-contained binary covering accounts, scaffolding,
live monitoring, steering, and crash-safe resumption:

```sh
# Manage named provider accounts (hidden prompt or piped stdin; zero keys in shell history)
smenos auth login anthropic --account anthropic-2
smenos auth list

# Scaffold and validate a starter package and a 7-key run directory
smenos init-package ./my-problem --objective catalog
smenos init ./runs/run-1 --package ./my-problem --provider anthropic \
  --model claude-opus-4-6 --prices 5.0,0.5,25.0
smenos check ./runs/run-1

# Monitor and steer a live run without stopping sibling agents
smenos status ./runs/run-1
smenos results ./runs/run-1
smenos modify ./runs/run-1 2 --message "Focus on boundary cases" --brief ./focus/lens-a.md
smenos replace ./runs/run-1 1 --provider anthropic --model claude-opus-4-6 --account anthropic-2
smenos extend ./runs/run-1 --add-minutes 60 --budget-dollars 120
smenos stop ./runs/run-1

# Resume a stopped run in place or settle remaining queued submissions
smenos continue ./runs/run-1
smenos drain ./runs/run-1
```

Full reference: [Configuration & CLI](docs/configuration.md) ·
[Packages & Judges](docs/packages.md) · [Sandbox & Security](docs/security.md).

## Quick start

### Prerequisites

smenos runs natively on **Linux** (Bubblewrap + user `systemd` cgroup scopes)
and **macOS** (Apple Silicon / XNU Seatbelt `sandbox-exec` + `volfs`). On
macOS, no extra sandbox setup is required for packages whose judges do not need
nested sandboxing (for judges that execute untrusted submitted code in a child
`bwrap`, use a Linux Lima VM such as `limactl clone base <name>`). On Ubuntu
24.04+, allow unprivileged user namespaces for Bubblewrap:

```sh
sudo apt-get update && sudo apt-get install --yes bubblewrap apparmor-profiles
sudo tee /etc/apparmor.d/bwrap <<'EOF'
abi <abi/4.0>,
include <tunables/global>
profile bwrap /usr/bin/bwrap flags=(unconfined) { userns, }
EOF
sudo apparmor_parser -r /etc/apparmor.d/bwrap
```

### Install and launch a run

Install smenos, sign in once, scaffold a package and run, and launch:

```sh
cargo install --git https://github.com/vitsalis/smenos --locked smenos

smenos auth login anthropic
smenos init-package ./my-problem --objective single-direction
smenos init ./runs/run-1 --package ./my-problem \
  --provider anthropic --model claude-opus-4-6 --prices 5.0,0.5,25.0
smenos run ./runs/run-1
```

Inspect or stop the live run from another terminal:

```sh
smenos status ./runs/run-1
smenos stop ./runs/run-1
```

A minimal run configuration requires six keys (`provider` defaults to
`"openai-responses"`, while `smenos init` scaffolds seven keys); sandboxing,
saved accounts, upstream URLs, reasoning effort, and session timeouts fill in
automatically (see [docs/configuration.md](docs/configuration.md)):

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

## Development

```sh
cargo build --release --locked   # builds target/release/smenos
make lint                        # policy, boundaries, surface, rustfmt, clippy
make check                       # static gates + diff-scoped tests
make ci                          # full checks, release build, and metrics
```

## License

Released under the [MIT License](LICENSE).
