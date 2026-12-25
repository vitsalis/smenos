# Sandboxing and Credential Isolation

`smenos` defaults to `"sandbox": "bwrap"` in both `config.json` and
`judge.json`, isolating untrusted worker commands and judge stages with Linux
namespaces (`bubblewrap`), `systemd` user scopes, and a host-side Unix-socket
authentication proxy.

## Namespace and Filesystem Confinement

Every `"bwrap"` container starts with `--unshare-pid`, `--unshare-ipc`,
`--new-session`, `--die-with-parent`, `--clearenv` (with `bwrap` invoked under
an empty host environment so `/proc/1/environ` never exposes supervisor
variables), `--remount-ro /`, `/proc`, read-only `/dev` with a private tmpfs on
`/dev/shm`, read-only system mounts (`/usr`, `/etc`, `/nix/store`, and `/bin`,
`/sbin`, `/lib*` symlinks/dirs), and a curated `PATH` containing only
directories visible inside those system mounts. Under `--unshare-net`, nothing
from `/run/systemd/resolve` is mounted; when a worker enables
`"allow_host_network": true`, only regular resolver files
(`/run/systemd/resolve/stub-resolv.conf` and `/run/systemd/resolve/resolv.conf`)
are mounted read-only, never the directory or `io.systemd.Resolve` sockets.

| Boundary | Worker Agent (`"sandbox": "bwrap"`) | Judge `preflight` (`"bwrap"`) | Judge `command` & `recheck` (`"bwrap"`) |
|---|---|---|---|
| **Writable mounts (`rw`)** | `agents/<n>/`, `submit/<n>/`, private `/tmp` backed by `<run>/agent-tmp/<n>/` (wiped on each start/reset/replace/completion) | Private `/tmp`, private `HOME` (submission workdir is `ro`) | Fresh submission copy (`work/`), private `/tmp`, private `HOME` |
| **Read-only mounts (`ro`)** | System dirs, `bin/`, `smenos` binary, `/package` (`judge`, `judge.json`, and `.git` masked), objective baton dir (omitted when `isolated: true`) | System dirs, full `/package` (including `judge/`), staged submission files, optional `/results` (`mount_results: true`), stage script | System dirs, full `/package` (including `judge/`), optional `/results` (`mount_results: true`), stage script, in `recheck`: `$SMENOS_JUDGMENT` & `$SMENOS_COMMIT_DELTA` (`0400`) |
| **Hidden host paths** | Account `auth.json` files, `<run>/config.json`, `<run>/control.sock`, `<run>/journal.jsonl`, `<run>/proxy-usage/`, `<run>/agent-tmp/`, `<run>/submit-work/`, `<run>/results/`, sibling `agents/` & `submit/` dirs, host `$HOME` | Account `auth.json` files, `<run>/config.json`, `<run>/control.sock`, agent sessions, host `$HOME` | Account `auth.json` files, `<run>/config.json`, `<run>/control.sock`, agent sessions, host `$HOME` |
| **Network namespace** | `--unshare-net` by default (loopback only); host network + regular `resolv.conf` files only if `allow_host_network: true` | Always `--unshare-net` | Always `--unshare-net` |
| **Memory & task enforcement** | Optional `agent_memory_bytes` via `systemd-run --user --scope` (`MemoryMax`, `MemorySwapMax=0`, `TasksMax=4096`, `OOMPolicy=continue`) | Required `preflight.memory_bytes` via `systemd-run --user --scope` (`MemoryMax`, `MemorySwapMax=0`, `TasksMax=4096`, `OOMPolicy=kill`) | Required `memory_bytes` / `recheck.memory_bytes` via `systemd-run --user --scope` (`MemoryMax`, `MemorySwapMax=0`, `TasksMax=4096`, `OOMPolicy=kill`) |
| **Model proxy sockets** | `/run/smenos-proxy.sock` (`ro`), pinned to that slot's `(provider, api_base, account)` | None (`judge_proxy` never mounted in `preflight`) | Optional `/run/smenos-proxy/<name>.sock` (`ro`) for configured `judge_proxy` endpoints |

## Package Judge and `.git` Masking and Link Verification

Inside `"bwrap"` worker sandboxes, `/package` is mounted read-only, directory
entries among `/package/judge` and `/package/.git` are over-mounted with an
empty read-only `tmpfs`, and file entries among `/package/judge.json` and a
worktree `/package/.git` gitfile are over-mounted read-only with `/dev/null`.
Before starting any worker under `"bwrap"`, `smenos` inspects the host package
tree and refuses the run if any bypass condition exists:

1. **Top-level symlinks**: None of `<package>/judge`, `<package>/judge.json`,
   or `<package>/.git` may be a symbolic link.
2. **Internal judge symlinks**: Every symlink inside `<package>/judge/` must
   resolve (broken symlinks are refused) to a target inside the canonical
   `<package>/judge/` directory (internal symlinks inside `<package>/.git/`,
   such as `.git/hooks/*`, are allowed because `/package/.git` is completely
   over-mounted and never executed by judge stages).
3. **Cross-tree hardlinks**: Every file inside `<package>/judge/`,
   `<package>/judge.json`, or `<package>/.git` with link count `nlink > 1` has
   its `(dev, ino)` recorded; `smenos` walks the rest of `<package>/` and
   refuses the run if any agent-visible file shares an inode with a masked
   file.

## Submission Spool and Untrusted Cleanup Hardening

Each worker sees only its own `<run>/submit/<agent>/` directory. Before
inspecting any spooled request, the host supervisor moves the completed request
directory into the unmounted `<run>/submit-work/` staging workspace so the
worker cannot swap or add directory entries by path during inspection, and
copies each verified regular attachment (`nlink == 1`) into a fresh host-owned
staging file before publishing to `<run>/results/`, severing any open writable
file descriptors the worker retained on the moved spool files. Spool
`request.json` payloads are capped at `1 MiB`, and each submission enforces
`max_submission_files` (`64` default) and `max_submission_bytes` (`64 MiB`
default) while streaming attachment chunks so sparse or growing files are
rejected cleanly without filling host storage. On the host, the supervisor
opens staged submissions, agent journals, and inbox files through directory
file descriptors with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` (and `O_NONBLOCK`
on untrusted files), rejecting symlinks (`ELOOP`), FIFOs, device nodes, files
with `nlink != 1`, and names containing `/`, `..`, or control characters. When
starting turns, resetting legs, or replacing slots, untrusted `agents/<n>/` and
`agent-tmp/<n>/` trees are quarantined and removed fd-relatively with bounded
live-loop budgets and `O_PATH | O_DIRECTORY | O_NOFOLLOW` permission
normalization (`0700`) so deeply nested `chmod 000` trees cannot stall or
escape cleanup.

## Host Auth Reverse Proxy Protocol

Built-in workers under both `"sandbox": "bwrap"` and `"sandbox": "none"` (as
well as `"bwrap"` `judge_proxy` stages) never receive account `auth.json`
paths. Instead, the supervisor creates a private `0700` host socket directory
(`/tmp/smenos-proxy-<pid>-<seq>`) containing `0600` Unix domain listeners:

- **Strict URL validation**: `api_base` (and OAuth `auth_base` stored in
  `auth.json`) must use `https://` (plain `http://` is permitted only for
  loopback hosts `127.0.0.1`, `localhost`, and `[::1]`), contain no whitespace,
  control characters, userinfo (`@`), query string (`?`), or fragment (`#`), and
  have a valid ASCII hostname or bracketed IPv6 address and port (`1..=65535`).
- **Endpoint path and HTTP/1.1 pinning**: Each listener accepts only `HTTP/1.1`
  `POST` requests (rejecting `HTTP/1.0` with `505`) for its configured
  provider's exact upstream path (`/responses` for `"openai-responses"`,
  `/messages` for `"anthropic"`, `/chat/completions` for `"openrouter"`),
  rejecting any other method, request path, or host override.
- **Header allowlist and size caps**: Client `Authorization` and `x-api-key`
  headers are stripped; only `content-type`, `accept`, `session_id`,
  `anthropic-version`, and `anthropic-beta` (plus validated `content-length` or
  `transfer-encoding: chunked`) are forwarded. Request headers are capped at
  `16 KiB`, request bodies at `64 MiB`, and concurrent connections at `64` per
  listener.
- **Host credential injection, pooling, and authoritative token metering**: Each
  listener reuses a pooled TLS client, reads the account's `0600` `auth.json`
  (refreshing expiring ChatGPT OAuth tokens under `auth.json.lock`), injects
  `Authorization: Bearer <token>` or `x-api-key: <key>`, and meters SSE and JSON
  response token usage directly on the host into `<run>/proxy-usage/<n>.json`
  so worker tampering with `agents/<n>/journal.jsonl` cannot evade
  `budget_dollars` or `leg_budget_dollars`.

## Credential Storage Restrictions

`smenos auth login` places credentials in `~/.config/smenos/accounts/<account>/`
(mode `0700`, file mode `0600`). Run configurations reference credentials only
by named `account`, and `smenos` validates every worker and `judge_proxy`
account before starting:

- Account names must be `1..=64` ASCII characters matching `[a-z0-9][a-z0-9_-]*`
  and resolve strictly inside the configured accounts directory.
- Each account's `auth.json` must be a regular file (or a symlink resolving
  inside its own account directory) matching its configured `provider`.
- Agent `brief` files may not reside inside the accounts directory.

## Configuration Tradeoffs (`allow_host_network`, `sandbox: "none"`)

- **`"allow_host_network": true`** (top-level or per-agent, allowed only with
  `"sandbox": "bwrap"`): Omits `--unshare-net` and mounts regular host
  `resolv.conf` files read-only for affected workers so they can reach external
  hosts or package registries while keeping filesystem masking and host-proxied
  credentials intact; sandboxed judge stages always keep `--unshare-net`. Do
  not enable `allow_host_network` on untrusted packages or when workspace data
  must not leave the machine.
- **`"sandbox": "none"`**: Runs workers (or judge stages when `judge.json` sets
  `"sandbox": "none"`) directly as the host user with the inherited host
  environment (`HOME`, toolchain paths, etc., minus internal proxy/test hooks)
  and without namespace isolation or `/package/judge` masking
  (`allow_host_network` and `judge_proxy` are refused). Use `"sandbox": "none"`
  only in environments where `bwrap` user namespaces are unavailable and both
  the package and model commands are trusted.

To report a security boundary bypass under `"sandbox": "bwrap"`, follow
[SECURITY.md](../SECURITY.md).
