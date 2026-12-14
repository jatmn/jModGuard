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

cpus="$(nproc 2>/dev/null || echo 1)"
if [[ ! "$cpus" =~ ^[1-9][0-9]*$ ]] || (( cpus <= 1 || ${#scripts[@]} <= 2 )); then
  shellcheck -S warning "${scripts[@]}"
  echo "check-shellcheck: ok (${#scripts[@]} scripts)"
  exit 0
fi

# Keep sourced script clusters together so cross-file SC2034/SC2154 checks match
# a single invocation, while linting independent clusters in parallel.
publish_group=()
ci_group=()
other_scripts=()
for path in "${scripts[@]}"; do
  case "$path" in
    scripts/publish-image.sh|scripts/publish-image-test.sh)
      publish_group+=("$path")
      ;;
    scripts/ci-*.sh)
      ci_group+=("$path")
      ;;
    *)
      other_scripts+=("$path")
      ;;
  esac
done

tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT
pids=()
logs=()
run_group() {
  local idx="${#pids[@]}"
  local log="$tmp_dir/group-${idx}.log"
  logs+=("$log")
  shellcheck -S warning "$@" >"$log" 2>&1 &
  pids+=("$!")
}

[ "${#publish_group[@]}" -eq 0 ] || run_group "${publish_group[@]}"
[ "${#ci_group[@]}" -eq 0 ] || run_group "${ci_group[@]}"
if [ "${#other_scripts[@]}" -gt 0 ]; then
  other_workers=$((cpus > 2 ? cpus - 2 : 1))
  chunk=$(( (${#other_scripts[@]} + other_workers - 1) / other_workers ))
  for (( start = 0; start < ${#other_scripts[@]}; start += chunk )); do
    run_group "${other_scripts[@]:start:chunk}"
  done
fi

rc=0
for (( i = 0; i < ${#pids[@]}; i++ )); do
  group_rc=0
  wait "${pids[$i]}" || group_rc=$?
  if [ -s "${logs[$i]}" ]; then
    cat "${logs[$i]}" >&2
  fi
  if [ "$group_rc" -ne 0 ]; then
    rc="$group_rc"
  fi
done
[ "$rc" -eq 0 ] || exit "$rc"
echo "check-shellcheck: ok (${#scripts[@]} scripts)"
