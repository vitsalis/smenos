# Agent instructions

smenos runs a multi-agent research swarm on one machine: a researcher writes a
problem package and a run configuration, `swarm` starts `bash`-only agents on
it, each in its own sandbox, the agents submit files to the package's judge,
which updates the active objective baton (`record/`, `frontier/` or
`catalog/`), and the researcher follows the run in its run directory and with
`swarm status`. `README.md` explains how it behaves and how to run it; the code
is the reference for everything else.

## Commands

```
cargo build --release --locked   # the agent and swarm binaries
make check                       # before pushing: policy, fmt, clippy
make ci                          # everything CI runs
```

## Rules

- Three kinds of failure, never mixed. A broken invariant of our own is an
  assertion, which crashes. Wrong external input (a configuration, a model's
  tool call, a judge's output, a file) is a typed rejection that says what was
  wrong and what to do instead. A limit reached is visible to the user.
- Every dependency is pinned exactly; a new one needs approval first.
- No comments in Rust source, TOML/YAML configuration, or shell scripts
  (`scripts/check_policy.sh` enforces this).
- Documents are for people: what smenos is, how it behaves and how to run it.
  No code walk-throughs, plans or history. Update a document in the change that
  makes it untrue.

## Tests

Prefer end-to-end tests (`crates/agent/tests/end_to_end/` against a scripted
model API and `crates/swarm/tests/end_to_end/` against scripted agents). Write
a unit test only for behaviour no end-to-end test can reach. Write the failing
test first; never skip, delete or loosen a test to make a change pass; a flaky
test is a bug. Tests use no network and wait for a condition, never for a fixed
time.

## Workflow

- One change per branch `<github user>/<feature>`, in a worktree under
  `.worktrees/`, from `main`. One pull request per change.
- Commit messages: `type(scope): summary`, lowercase, imperative; the body says
  why and how it was verified.
- Run `make check` and the tests your change touches, then open the pull
  request. CI runs `make ci` on it; a red run is yours to fix. Use a draft only
  for work that is not finished.
- A change to the sandbox, credentials, the supervisor, an event's shape or a
  prompt gets a reviewer who did not write it and who tries to break it by
  running the attack or the failing case.
- Remove your worktree, branch and run data when the pull request is merged or
  abandoned.

## Running smenos

- Give each run its own run directory.
- Never print, log or copy any `auth_file` sign-in file.
- Stop only the processes you started, by pid (`kill -TERM <pid>` on
  `swarm run`). Never stop processes by name or pattern.
