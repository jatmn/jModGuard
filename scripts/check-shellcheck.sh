#!/usr/bin/env bash
# Lint tracked shell scripts and Git hooks with shellcheck at warning severity.
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
cd "$root"

scripts=()
while IFS= read -r -d '' path; do
  scripts+=("$path")
done < <(git ls-files -z '*.sh' '.githooks/*')

if [ "${#scripts[@]}" -eq 0 ]; then
  echo 'check-shellcheck: no tracked shell scripts found' >&2
  exit 1
fi

if ! command -v shellcheck >/dev/null 2>&1; then
  if [ "${GITHUB_ACTIONS:-}" = true ] || [ "${JMODGUARD_REQUIRE_SHELLCHECK:-0}" = 1 ]; then
    echo 'check-shellcheck: shellcheck is required in CI (install with: apt-get install -y shellcheck)' >&2
    exit 2
  fi
  echo 'check-shellcheck: shellcheck not installed locally; skipping shell lint' >&2
  exit 0
fi

shellcheck -S warning "${scripts[@]}"
echo "check-shellcheck: ok (${#scripts[@]} scripts)"
