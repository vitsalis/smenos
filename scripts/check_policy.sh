#!/usr/bin/env bash
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

failures=0

fail() {
  printf 'policy: %s\n' "$1"
  failures=$((failures + 1))
}

mapfile -t files < <(git ls-files --cached --others --exclude-standard)

select_files() {
  local pattern="$1"
  printf '%s\n' "${files[@]}" | grep -E "$pattern" || true
}

check_pattern() {
  local description="$1"
  local pattern="$2"
  local selector="$3"
  local selected
  mapfile -t selected < <(select_files "$selector")
  if [ "${#selected[@]}" -eq 0 ]; then
    return 0
  fi
  if grep -nHE "$pattern" "${selected[@]}"; then
    fail "$description"
  fi
}

check_pattern "comments are not allowed in code" '(^|[[:space:]])//|/\*([[:space:]*]|$)' '\.rs$'
check_pattern "comments are not allowed in configuration" '(^|[[:space:]])#' '\.(toml|ya?ml)$'

mapfile -t shell_files < <(select_files '\.sh$')
if [ "${#shell_files[@]}" -gt 0 ]; then
  if awk 'FNR == 1 && /^#!/ { next } /(^|[ \t])#/ { print FILENAME ":" FNR ": " $0; found = 1 } END { exit !found }' "${shell_files[@]}"; then
    fail "comments are not allowed in shell scripts"
  fi
fi

mapfile -t documentation_files < <(printf '%s\n' "${files[@]}" | grep -E '(^|/)(README|CHANGELOG)[^/]*$|(^|/)docs/|\.md$' | grep -vE '^README\.md$|^SECURITY\.md$|^docs/[a-z0-9_-]+\.md$|^crates/agent/prompt\.md$|^\.agents/skills/[^/]+/SKILL\.md$|(^|/)(AGENTS|CLAUDE)\.md$' || true)
if [ "${#documentation_files[@]}" -gt 0 ]; then
  printf '%s\n' "${documentation_files[@]}"
  fail "documentation files are allowed only as README.md, SECURITY.md, docs/[a-z0-9_-]+.md, crates/agent/prompt.md, AGENTS.md, CLAUDE.md and .agents/skills/*/SKILL.md"
fi

if git grep --untracked -InE 'SWARM_|AGENT_SESSION' -- . ':!scripts/check_policy.sh'; then
  fail "legacy SWARM_* and AGENT_SESSION environment variable names are not allowed"
fi

if [ "$failures" -gt 0 ]; then
  exit 1
fi
printf 'policy: ok\n'
