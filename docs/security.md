# Sandboxing and Credential Isolation

`smenos` defaults to `"sandbox": "os"` (when `"sandbox"` is omitted or set to
`"os"`) in `config.json` and in `manifest.json` `judge` and custom `referee`
commands, resolving to `"bwrap"` on Linux and `"seatbelt"` on macOS. Explicit
`"bwrap"` on macOS or `"seatbelt"` on Linux fails closed. Both backends isolate
worker commands, judge executions, and custom referees behind an allowlist
filesystem boundary and a host-side Unix-socket authentication proxy.

## Linux Bubblewrap and macOS Seatbelt Confinement

On **Linux (`"bwrap"`)**, every container starts with `--unshare-pid`,
`--unshare-ipc`, `--new-session`, `--die-with-parent`, `--clearenv`,
`--remount-ro /`, `/proc`, read-only `/dev` with a private tmpfs on `/dev/shm`,
read-only system mounts (`/usr`, `/etc`, `/nix/store`, `/bin`, `/sbin`,
`/lib*`), and synchronous `systemd-run --user --scope` cgroup v2 limits. Under
`--unshare-net`, nothing from `/run/systemd/resolve` is mounted; when a worker
enables `"allow_host_network": true`, only regular resolver files are mounted
read-only.

On **macOS (`"seatbelt"`)**, every process runs in an isolated POSIX session
(`setsid`) under `/usr/bin/sandbox-exec` with `(deny default)`,
`(deny process-info*)`, `(deny ipc*)`, `(allow process-info* (target self))`
and an 8-rule `sysctl-read` allowlist (blocking `KERN_PROCARGS2` cross-process
argument and environment inspection), zero `mach-lookup` services both offline
and online, writable-root `unlink`/`create` locks, immutable-flag and ACL
denials (`file-write-flags`, `file-write-acl`), and per-slot Unix proxy socket
pinning. Because macOS lacks unprivileged PID namespaces and forbids nested
`sandbox-exec` (`sandbox_apply: Operation not permitted`), memory and process
caps are sampled (`100 ms`) rather than synchronous, and a short-lived parent
that places a child into a new process group or session (`set -m`, `setpgid`,
`setsid`, `start_new_session=True`) and exits between `100 ms` `ps` polls can
leave a sandboxed process running after `smenos stop`. Packages whose judges
execute untrusted submitted code inside a child `bwrap`, or runs requiring
strict PID/IPC namespace containment, belong inside a Linux Lima `vz` VM
(`limactl clone base <name>`).

| Boundary | Worker Agent (`"bwrap"` / `"seatbelt"`) | Judge `command` (`"bwrap"` / `"seatbelt"`) | Custom Referee `command` (`"bwrap"` / `"seatbelt"`) |
|---|---|---|---|
| **Writable roots (`rw`)** | `agents/<n>/` (with `<package>/workspace/` layered via `bwrap --overlay` on Linux or regular-file copy), `submit/<n>/`, leg-scoped temp dir (`<run>/agent-tmp/<n>/<leg>/`, mounted at `/tmp` on Linux or `$TMPDIR` on macOS) | Scratch temp dir (`/tmp` or `$TMPDIR`), private `HOME` | Scratch temp dir (`/tmp` or `$TMPDIR`), private `HOME`, persistent `$SMENOS_REFEREE_STATE` (`referee-state/slot-<n>/` or `referee-state/swarm/`) |
| **Read-only roots (`ro`)** | System/toolchain dirs, `bin/`, `smenos` binary, `$PACKAGE` (`<package>/public/` or empty read-only dir), `$SMENOS_BATON` (live baton for `"observe"`, leg-start snapshot for `"seed"`, `self_settled.json` only on `"blind"` `catalog` legs `>= 2`, omitted otherwise) | System/toolchain dirs, `$PACKAGE` (`manifest.json`, `.git`, and `referee/` masked or denied), `$SMENOS_SUBMISSION`, point-in-time baton snapshot `$SMENOS_BATON`, stage runner | System/toolchain dirs, `$PACKAGE` (`public/` and `referee/` only), `$SMENOS_BATON` (omitted for `"blind"` `"slot"` scope), stage runner |
| **Hidden host paths** | `<package>/manifest.json`, `<package>/judge/`, `<package>/referee/`, `<package>/baseline/`, `<package>/.git/`, account `auth.json` files, `<run>/config.json`, `<run>/control.sock`, `<run>/journal.jsonl`, `<run>/proxy-usage/`, `<run>/submit-work/`, `<run>/results/`, `<run>/leg-archives/`, `<run>/referee-state/`, sibling `agents/` & `submit/` dirs, host `$HOME` (on macOS only `~/.rustup`, `~/.cargo/bin`, and `~/.elan` are exposed `ro` with private `CARGO_HOME`) | `<package>/manifest.json`, `<package>/referee/`, `<package>/.git/`, account `auth.json` files, `<run>/config.json`, `<run>/control.sock`, `<run>/referee-state/`, worker sessions, host `$HOME` | `<package>/manifest.json`, `<package>/judge/`, `<package>/baseline/`, `<package>/workspace/`, `<package>/.git/`, account `auth.json` files, `<run>/` (except own `referee-state/`), host `$HOME` |
| **Network confinement** | Isolated by default (`--unshare-net` on Linux; proxy Unix socket only on macOS); outbound IP + DNS (`resolv.conf` / `mDNSResponder`) only if `allow_host_network: true` | Always offline (except optional `$SMENOS_PROXY_SOCKET`) | Always offline (except optional `$SMENOS_PROXY_SOCKET`) |
| **Resource enforcement** | Linux: `systemd-run --user --scope` (`MemoryMax`, `MemorySwapMax=0`, `CPUQuota`, `TasksMax=4096`, `OOMPolicy=continue`). macOS: host `100 ms` `ps` + `footprint` physical-footprint sampler and pre-kill snapshot reaper (`agent_cpus` rejected) | Linux: `systemd-run` (`OOMPolicy=kill`) + `time_limit_seconds`. macOS: sampled `footprint` scope kill + pre-kill descendant reaper + `1 s` post-kill pipe backstop + `time_limit_seconds` | Linux: `systemd-run` (`OOMPolicy=kill`) + `time_limit_seconds`. macOS: sampled `footprint` scope kill + pre-kill descendant reaper + `1 s` post-kill pipe backstop + `time_limit_seconds` |
| **Model proxy socket** | `$SMENOS_PROXY_SOCKET` (`/run/smenos-proxy.sock` on Linux, per-slot `/private/tmp/smenos-proxy-.../<n>.sock` literal on macOS), pinned to `(provider, api_base, account)` | Optional `$SMENOS_PROXY_SOCKET` when `config.json` sets `judge_model`, metered against `judge_budget_dollars` | Optional `$SMENOS_PROXY_SOCKET` when `config.json` sets `referee_model`, metered against `budget_dollars` |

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
trees (including `0000` directories) are cleaned descriptor-relatively via
`/proc/self/fd` on Linux and `/.vol/<dev>/<ino>` (`volfs`) on macOS with
`O_NOFOLLOW` permission normalization (`0700`), and submission filenames reject
case-folded and duplicate collisions on case-insensitive APFS.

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

- **`"allow_host_network": true`** (allowed with `"bwrap"` or `"seatbelt"`):
  Allows outbound IP and DNS resolution for affected workers while keeping
  allowlist filesystem confinement, host-proxied credentials, and offline
  judges intact.
- **`"sandbox": "none"`**: Runs workers (or `judge.command` / `referee.command`
  when `manifest.json` sets `"sandbox": "none"`) directly as the host user
  without sandbox isolation (`allow_host_network` is refused; internal
  `SMENOS_*` proxy variables are scrubbed while host toolchain variables remain
  available, and `smenos check` emits a warning). Use only when OS sandboxing
  is unavailable and both package and model commands are trusted.

To report a security boundary bypass under `"bwrap"` or `"seatbelt"`, follow
[SECURITY.md](../SECURITY.md).
