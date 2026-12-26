# Agent instructions

smenos runs a multi-agent research swarm on one Linux machine: a researcher
writes a problem package and a run configuration, `smenos run` starts
`bash`-only agents on it, each in its own sandbox, the agents submit files to
the package's judge, which updates the active objective baton (`record/`,
`frontier/` or `catalog/`), and the researcher follows and steers the run in
its run directory and with `smenos status`. `README.md` and `docs/`
(`docs/configuration.md`, `docs/packages.md`, `docs/security.md`) explain how
it behaves and how to run it; the code is the reference for everything else.

## Commands

```
cargo build --release --locked   # builds target/release/smenos
make lint                        # policy, boundaries, surface, fmt, clippy
make check                       # static gates + diff-scoped tests
make ci                          # everything CI runs
```

## Rules

- Three kinds of failure, never mixed. A broken invariant of our own is an
  assertion, which crashes. Wrong external input (a configuration, a model's
  tool call, a judge's output, a file) is a typed rejection that says what was
  wrong and what to do instead. A limit reached is visible to the user.
- Every dependency is pinned exactly; a new one needs approval first.
- No comments or docstrings in code or configuration: `scripts/check_policy.py`
  rejects comments in Rust (`//`, `/* */`), Python (`#` and module, class, or
  function `"""docstrings"""`), TOML, YAML, Makefiles, and shell scripts.
- Wrap all Markdown prose lines at 80 columns (`scripts/check_surface.py`
  enforces an 80-column limit on `.md` prose, and `.md` files are allowed only
  at `README.md`, `SECURITY.md`, `docs/*.md`, `crates/agent/prompt.md`,
  `AGENTS.md`, `CLAUDE.md`, and `.agents/skills/*/SKILL.md`). Keep every source
  file at or under 1500 lines (`scripts/check_boundaries.py`).
- Documents are for people: what smenos is, how it behaves and how to run it.
  No code walk-throughs, plans or history. Update a document in the change that
  makes it untrue.

## Tests

Prefer end-to-end tests (`crates/agent/tests/end_to_end/` against a scripted
model API and `crates/smenos/tests/end_to_end/` against scripted agents).
`crates/smenos` is a binary-only crate with no `--lib` target: run
`cargo test -p smenos --test <target>` or `cargo test -p smenos` (never
`cargo test --lib -p smenos`). Write a unit test only for behaviour no
end-to-end test can reach. Write the failing test first; never skip, delete or
loosen a test to make a change pass; a flaky test is a bug. Tests use no
network and wait for a condition (polling with `std::thread::yield_now()` or
channels), never `std::thread::sleep` or shell `sleep`
(`scripts/check_test_sleeps.py` rejects fixed sleeps).

## Workflow

- One change per branch `<github user>/<feature>`, in a worktree under
  `.worktrees/`, from `main`. One pull request per change.
- Squash worktree checkpoint commits onto the branch's merge-base with
  `git reset --soft "$(git merge-base HEAD main)"` (never soft-reset onto a
  moved `main` or `origin/main`, which folds unrelated commits into your diff).
- Commit messages: `type(scope): summary`, lowercase, imperative; the body says
  why and how it was verified.
- Run `make check` and the tests your change touches, then open the pull
  request. CI runs `make ci` on it; a red run is yours to fix. Check GitHub
  Actions status with `gh run list --branch <branch>` and `gh run view <id>`
  (do not use `gh pr checks` or `gh pr view --json statusCheckRollup`, which
  fail with GraphQL `403` under fine-grained tokens lacking `checks:read`). Use
  a draft only for work that is not finished.
- A change to the sandbox, credentials, the supervisor, an event's shape or a
  prompt gets a reviewer who did not write it and who tries to break it by
  running the attack or the failing case.
- Remove your worktree, branch and run data when the pull request is merged or
  abandoned.

## Running smenos

- Give each run its own run directory.
- Sign in with `smenos auth login` (`account` in `config.json`). Never print,
  log or copy any account `auth.json` sign-in or credential file.
- Stop live runs and background helper jobs cleanly with `smenos stop <run>` or
  by signaling only the exact process PID you recorded (`kill -TERM <pid>`).
  Never use `pkill` or `killall` by name or pattern.
