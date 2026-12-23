<h1 align="center">smenos</h1>

<p align="center">
  <strong>Durable, sandboxed multi-agent research swarms.</strong>
</p>

<p align="center">
  <a href="#quick-start">Quick start</a> · <a href="docs/configuration.md">Configuration</a> · <a href="docs/packages.md">Packages</a> · <a href="docs/security.md">Security</a>
</p>

`smenos` supervises a fleet of `bash`-only agents working in parallel on a
formal problem package and an executable judge. Every turn, trace, submission,
verdict, and baton update is stored as plain files in the run directory, with no
background daemon, external database, or rigid tool middleware.

## Quick start

Check [Prerequisites](#prerequisites) (`bwrap` and `systemd-run --user` on
Linux), install `smenos`, sign in once, scaffold a package and run, and launch:

```sh
cargo install --git https://github.com/vitsalis/smenos --locked smenos

smenos auth login anthropic
smenos init-package ./my-problem --objective single-direction
smenos init ./runs/run-1 --package ./my-problem \
  --provider anthropic --model claude-opus-4-6
smenos run ./runs/run-1
```

Inspect or stop the live run from another terminal:

```sh
smenos status ./runs/run-1
smenos status ./runs/run-1 --json
smenos stop ./runs/run-1
```

A minimal `<run>/config.json` requires seven keys; `sandbox` (`"bwrap"`),
`account`, `api_base`, `reasoning_effort` (`"high"`), and session timeouts fill
in automatically (see [docs/configuration.md](docs/configuration.md)):

```json
{
  "package": "./my-problem",
  "agents": 4,
  "provider": "anthropic",
  "model": "claude-opus-4-6",
  "minutes": 30,
  "budget_dollars": 25,
  "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 }
}
```

## `smenos` is built around four ideas

1. [Minimal `bash`-only workers and `.jsonl` durability][idea-1]
2. [Zero-secret `bubblewrap` sandboxes and host auth proxy][idea-2]
3. [Artifact-mediated coordination and three objective batons][idea-3]
4. [Clean-artifact `relay` legs and steering][idea-4]

[idea-1]: #1-minimal-bash-only-workers-and-jsonl-durability
[idea-2]: #2-zero-secret-bubblewrap-sandboxes-and-host-auth-proxy
[idea-3]: #3-artifact-mediated-coordination-and-three-objective-batons
[idea-4]: #4-clean-artifact-relay-legs-and-steering

### 1. Minimal `bash`-only workers and `.jsonl` durability

<p align="center"><img src="assets/worker-durability.svg" alt="Worker loop and append-only jsonl durable state" width="100%"></p>

Inspired by Microsoft Research's
[FreeHand](https://github.com/microsoft/FreeHand) (an independent Rust
implementation, not built on FreeHand's codebase), each worker receives a
~200-word mechanics-only runtime prompt and a single `bash` tool (`bash -lc`).
Editing files, compiling code, running experiments, and calling `submit`,
`results`, or `retract` all run through standard shell commands in `work/`.

Durable execution needs no external database: all state lives in crash-safe,
append-only `.jsonl` logs (`journal.jsonl`, `traces/<n>.jsonl`, per-agent
`journal.jsonl` and `transcript.json`) and sanitized `parts/<part>/` snapshots.
Interrupted or budget-capped runs replay deterministically and resume in place
with `smenos continue <run>` or finish unjudged queues with
`smenos drain <run>`.

### 2. Zero-secret `bubblewrap` sandboxes and host auth proxy

<p align="center"><img src="assets/sandbox-proxy.svg" alt="Bubblewrap confinement and host credential proxy" width="100%"></p>

Under `"sandbox": "bwrap"` (the default), agents and judge stages execute in
separate Linux user, PID, mount, and `--unshare-net` namespaces with
`--clearenv` and `systemd-run --user` memory limits. `/package/judge` and
`/package/judge.json` are masked inside agent sandboxes after preflight
symlink and hardlink checks (see [docs/security.md](docs/security.md)).

API keys and OAuth tokens stay on the host in `0600` account files and never
enter any sandbox. Workers talk to `/run/smenos-proxy.sock` (and judges to
optional `/run/smenos-proxy/<name>.sock` endpoints), where the host supervisor
pins the upstream URL (`/responses`, `/messages`, or `/chat/completions`) and
injects credentials. Remote cloud microVM sandboxes are planned if there is
demand to scale swarms beyond a single Linux host.

### 3. Artifact-mediated coordination and three objective batons

Agents never share a mutable scratchpad or group chat. Instead, each agent works
in its own private directory and submits candidate files to the package's
**Judge**, an isolated program you write that tests whether an answer is valid
and scores or classifies it (see [docs/packages.md](docs/packages.md)).

Accepted submissions advance one of three shared, read-only objective batons:
`single-direction` (`record/`, best scalar score), `pareto-frontier`
(`frontier/`, non-dominated multi-metric tradeoffs), or `catalog` (`catalog/`,
distinct verified findings keyed by `dedup_key`, with optional `withdraws` to
supersede or refute earlier entries). Baton metadata omits judge commentary so
one judgment's prose never anchors sibling agents.

### 4. Clean-artifact `relay` legs and steering

<p align="center"><img src="assets/relay-steering.svg" alt="Parallel agents progressing with Judge updates, Referee leg resets, and Researcher steering" width="100%"></p>

In long runs, an agent can spend hours defending a dead-end approach as its
context fills up. Enabling `relay` adds a host **Referee** alongside the Judge:
while the **Judge** verifies candidate answers, the **Referee** monitors each
agent's progress and resets any slot that stalls or reaches its per-leg budget
cap, wiping its workspace clean and seeding the next leg strictly from the
latest verified baton files.

A run works in autonomous multi-hour waves: let the swarm explore for 1 to 2
hours, inspect accumulated results (`smenos status <run>`, or `--json` for
your own coding agent), **steer** the swarm by redirecting roles, swapping
models, or extending budget (`smenos modify`, `smenos replace`, `smenos extend`,
`smenos continue`), and let the next wave run. A dedicated interactive steering
TUI is planned if there is demand.

## Models, multi-account sharding, and mixed-model roles

| Provider (`provider`) | Sign in (`~/.config/smenos/accounts/<account>/auth.json`) | Upstream path |
|---|---|---|
| `"openai-responses"` (default) | `smenos auth login openai` (API key) or `smenos auth login openai --chatgpt --client-id <id>` (ChatGPT OAuth with locked auto-refresh) | `/responses` |
| `"anthropic"` | `smenos auth login anthropic [--account <name>]` | `/messages` |
| `"openrouter"` | `smenos auth login openrouter [--account <name>]` | `/chat/completions` |

Log into multiple named accounts (`anthropic-2`, `anthropic-judge`) to shard
rate limits (usage-limit responses quiesce only slots sharing that credential)
and combine model families across worker `roles` and `judge_proxy`:

```json
{
  "package": "./my-problem",
  "agents": 4,
  "minutes": 60,
  "budget_dollars": 40,
  "prices": { "input": 5.0, "cached_input": 0.5, "output": 25.0 },
  "roles": [
    { "name": "claude-a", "count": 1, "provider": "anthropic", "account": "anthropic", "model": "claude-opus-4-6" },
    { "name": "claude-b", "count": 1, "provider": "anthropic", "account": "anthropic-2", "model": "claude-opus-4-6" },
    {
      "name": "gpt", "count": 1, "provider": "openai-responses", "account": "openai",
      "model": "gpt-5", "prices": { "input": 1.25, "cached_input": 0.125, "output": 10.0 }
    },
    {
      "name": "r1", "count": 1, "provider": "openrouter", "account": "openrouter",
      "model": "deepseek/deepseek-r1", "prices": { "input": 0.55, "cached_input": 0.14, "output": 2.19 }
    }
  ],
  "relay": { "leg_budget_dollars": 4.0, "stretch_targets": true },
  "judge_proxy": { "verifier": { "provider": "anthropic", "account": "anthropic-judge" } }
}
```

Full reference: [Configuration & CLI](docs/configuration.md) ·
[Packages & Judges](docs/packages.md) · [Sandbox & Security](docs/security.md).

## Prerequisites

`smenos` runs on Linux with `bash`, `sh`, `bubblewrap` (`bwrap`), and `systemd`
(`systemd-run --user` for `memory_bytes` and `agent_memory_bytes`). On Ubuntu
24.04+, allow unprivileged user namespaces for `/usr/bin/bwrap`:

```sh
sudo apt-get update && sudo apt-get install --yes bubblewrap apparmor-profiles
sudo tee /etc/apparmor.d/bwrap <<'EOF'
abi <abi/4.0>,
include <tunables/global>
profile bwrap /usr/bin/bwrap flags=(unconfined) { userns, }
EOF
sudo apparmor_parser -r /etc/apparmor.d/bwrap
```

## Development

```sh
cargo build --release --locked   # builds target/release/smenos
make check                       # policy, rustfmt, clippy
make ci                          # checks + full end-to-end test suites
```

## License

Released under the [MIT License](LICENSE).
