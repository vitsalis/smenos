# Sandboxing and Credential Isolation

`smenos` defaults to `"sandbox": "bwrap"` in `config.json` and in
`manifest.json` `judge` and custom `referee` commands, isolating untrusted
worker commands, judge executions, and custom referees with Linux namespaces
(`bubblewrap`), `systemd` user scopes, and a host-side Unix-socket
authentication proxy.

## Namespace and Allowlist Filesystem Confinement

Every `"bwrap"` container starts with `--unshare-pid`, `--unshare-ipc`,
`--new-session`, `--die-with-parent`, `--clearenv` (invoked under an empty host
environment so `/proc/1/environ` never exposes supervisor variables),
`--remount-ro /`, `/proc`, read-only `/dev` with a private tmpfs on `/dev/shm`,
read-only system mounts (`/usr`, `/etc`, `/nix/store`, and `/bin`, `/sbin`,
`/lib*`), and a curated `PATH`. Under `--unshare-net`, nothing from
`/run/systemd/resolve` is mounted; when a worker enables `"allow_host_network":
true`, only regular resolver files are mounted read-only.

| Boundary | Worker Agent (`"sandbox": "bwrap"`) | Judge `command` (`"sandbox": "bwrap"`) | Custom Referee `command` (`"sandbox": "bwrap"`) |
|---|---|---|---|
| **Writable mounts (`rw`)** | `agents/<n>/` (with `<package>/workspace/` layered under `agents/<n>/work/` via automatic `bwrap --overlay` detection or regular-file copy fallback), `submit/<n>/`, private `/tmp` (`<run>/agent-tmp/<n>/`) | Private `/tmp` (use for scratch builds), private `HOME` | Private `/tmp`, private `HOME`, persistent `/referee-state` (`$SMENOS_REFEREE_STATE`: `referee-state/slot-<n>/` or `referee-state/swarm/`) |
| **Read-only mounts (`ro`)** | System dirs, `bin/`, `smenos` binary, `<package>/public/` at `/package` (or empty `ro` tmpfs), `/baton` (`$SMENOS_BATON`: live baton for `"observe"`, leg-start snapshot for `"seed"`, `/baton/self_settled.json` only on `"blind"` `catalog` legs `>= 2`, omitted otherwise) | System dirs, `/package` (`manifest.json`, `.git`, and `referee/` masked), `/submission` (`$SMENOS_SUBMISSION`), immutable point-in-time baton snapshot at `/baton` (`$SMENOS_BATON`), stage runner | System dirs, `/package` (`public/` and `referee/` only), `/baton` (`$SMENOS_BATON`, omitted for `"blind"` `"slot"` scope), stage runner |
| **Hidden host paths** | `<package>/manifest.json`, `<package>/judge/`, `<package>/referee/`, `<package>/baseline/`, `<package>/.git/`, account `auth.json` files, `<run>/config.json`, `<run>/control.sock`, `<run>/journal.jsonl`, `<run>/proxy-usage/`, `<run>/submit-work/`, `<run>/results/`, `<run>/leg-archives/`, `<run>/referee-state/`, sibling `agents/` & `submit/` dirs, host `$HOME` | `<package>/manifest.json`, `<package>/referee/`, `<package>/.git/`, account `auth.json` files, `<run>/config.json`, `<run>/control.sock`, `<run>/referee-state/`, worker sessions, host `$HOME` | `<package>/manifest.json`, `<package>/judge/`, `<package>/baseline/`, `<package>/workspace/`, `<package>/.git/`, account `auth.json` files, `<run>/` (except own `referee-state/`), host `$HOME` |
| **Network namespace** | `--unshare-net` by default; host network + regular `resolv.conf` files only if `allow_host_network: true` | Always `--unshare-net` | Always `--unshare-net` |
| **Resource enforcement** | Optional `agent_memory_bytes` and `agent_cpus` (`CPUQuota`) via `systemd-run --user --scope` (`MemorySwapMax=0`, `TasksMax=4096`, `OOMPolicy=continue`) | Required `judge.memory_bytes` via `systemd-run --user --scope` (`MemorySwapMax=0`, `TasksMax=4096`, `OOMPolicy=kill`) and `judge.time_limit_seconds` | `referee.memory_bytes` (default `512 MiB`) via `systemd-run --user --scope` (`MemorySwapMax=0`, `TasksMax=4096`, `OOMPolicy=kill`) and `referee.time_limit_seconds` |
| **Model proxy socket** | `/run/smenos-proxy.sock` (`ro`), pinned to that slot's `(provider, api_base, account)` | Optional `/run/smenos-proxy.sock` (`$SMENOS_PROXY_SOCKET`, `ro`) when `config.json` sets `judge_model`, metered against `judge_budget_dollars` | Optional `/run/smenos-proxy.sock` (`$SMENOS_PROXY_SOCKET`, `ro`) when `config.json` sets `referee_model`, metered against `budget_dollars` |

## Fail-Closed Package Mounts and Link Verification

Workers never mount the package root directory. Instead, `smenos` mounts only
`<package>/public/` at `/package` (or an empty read-only `tmpfs` if `public/`
is absent) and layers `<package>/workspace/` as the read-only lower directory
of `bwrap --overlay` under `agents/<n>/work/`. Before starting any run or
passing `smenos check`, `smenos` verifies the package tree:

1. **No escaping symlinks**: Symlinks inside `public/` must resolve strictly
   within `public/`; `workspace/` and `baseline/` accept regular files and
   directories only; symlinks inside `judge/` and `referee/` must resolve
   strictly within their respective directory.
2. **Cross-tree hardlink ban**: Every inode inside `<package>/judge/` and
   `<package>/referee/` is recorded, and `smenos` refuses the package if any
   file in `public/`, `workspace/`, or `baseline/` shares an inode with
   `judge/` or `referee/`.
3. **Blind-slot non-interference**: Slots resolved to `baton: "blind"`
   (forbidden on `single-direction`) never mount peer baton entries or
   `rejected.json` (mounting only their own prior-leg accepted
   `{"key", "score"?}` list at `/baton/self_settled.json` on `catalog` legs
   `>= 2`), exclude their rejections from `<baton>/rejected.json`, and redact
   global standings in `results` and inbox notifications.

## Submission Spool and Untrusted Cleanup Hardening

Each worker sees only its own `<run>/submit/<agent>/` directory. Before
inspecting any spooled request, the host supervisor moves the completed request
directory into the unmounted `<run>/submit-work/` workspace and copies verified
single-link regular attachments (`nlink == 1`) into fresh host-owned files
before publishing to `<run>/results/`, severing open writable file descriptors
retained by the worker. Spool payloads enforce `1 MiB` metadata caps,
`max_submission_files` (`64` default), and `max_submission_bytes` (`64 MiB`
default). Untrusted `agents/<n>/`, `agent-tmp/<n>/`, and `agent-overlay/<n>/`
trees (including `0000` kernel `overlayfs` workdirs) are cleaned fd-relatively
with `O_NOFOLLOW` permission normalization (`0700`).

## Host Auth Reverse Proxy and Authoritative Metering

Built-in workers and judges never receive account `auth.json` paths. The host
supervisor creates a `0700` socket directory (`/tmp/smenos-proxy-<pid>-<seq>`)
with `0600` Unix domain listeners:

- **Strict URL and endpoint pinning**: `api_base` (and OAuth `auth_base`) must
  use `https://` (or loopback `http://127.0.0.1`, `localhost`, `[::1]`) with no
  userinfo, query, or fragment. Listeners accept only `HTTP/1.1` `POST`
  requests to the configured provider's exact upstream path (`/responses`,
  `/messages`, or `/chat/completions`).
- **Header allowlist and size caps**: Client `Authorization` and `x-api-key`
  headers are stripped; headers are capped at `16 KiB`, bodies at `64 MiB`, and
  concurrent connections at `64` per listener.
- **Host token and budget enforcement**: The proxy injects credentials from
  `~/.config/smenos/accounts/<account>/auth.json` (`0600`) and meters SSE and
  JSON token usage directly on the host into `<run>/proxy-usage/<n>.json`,
  `<run>/proxy-usage/judge.json`, and `<run>/proxy-usage/referee.json`. Judge
  and referee proxy listeners additionally pin the JSON request `"model"` to
  `judge_model` or `referee_model`, reject `service_tier` / `background`
  billing escalations, serialize in-flight requests per slot, and charge
  conservative byte-based token estimates if a `2xx` stream closes without a
  provider usage block, so neither workers tampering with
  `agents/<n>/journal.jsonl` nor judge or referee scripts omitting spend can
  evade `budget_dollars`, `leg_dollars`, or `judge_budget_dollars`.

## Configuration Tradeoffs (`allow_host_network`, `sandbox: "none"`)

- **`"allow_host_network": true`** (allowed only with `"sandbox": "bwrap"`):
  Omits `--unshare-net` for affected workers while keeping allowlist filesystem
  mounts, host-proxied credentials, and `--unshare-net` judges intact.
- **`"sandbox": "none"`**: Runs workers (or `judge.command` / `referee.command`
  when `manifest.json` sets `"sandbox": "none"`) directly as the host user
  without namespace isolation (`allow_host_network` is refused; internal
  `SMENOS_*` proxy variables are scrubbed while host toolchain variables remain
  available, and `smenos check` emits a warning). Use only when `bwrap` user
  namespaces are unavailable and both package and model commands are trusted.

To report a security boundary bypass under `"sandbox": "bwrap"`, follow
[SECURITY.md](../SECURITY.md).
