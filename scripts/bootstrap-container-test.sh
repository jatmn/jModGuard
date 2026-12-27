#!/usr/bin/env bash
# Exercise the fixed shell handoff/fallback without a live Bunny container.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
scratch="$(mktemp -d "${TMPDIR:-/tmp}/jmodguard-bootstrap-XXXXXX")"
trap 'rm -rf "$scratch"' EXIT
mkdir -p "$scratch/updates"
release="sha256:$(printf 'a%.0s' {1..64})"
sed -e "s#/usr/local/bin/jmodguard-launcher#$scratch/baked#g" \
    -e "s#/tmp/jmodguard-launcher-next#$scratch/control#g" \
    -e "s#/tmp/jmodguard-updates/#$scratch/updates/#g" \
    "$root/scripts/bootstrap-container.sh" >"$scratch/bootstrap"
cat >"$scratch/baked" <<'SH'
#!/bin/sh
# After a failed replacement the baked launcher runs again and is told which one
# failed. The owner then asks for the same one once more.
if [ -e "$TEST_ROOT/candidate-ran" ]; then
  [ "${JMODGUARD_LAUNCHER_FAILED:-}" = "$TEST_RELEASE" ] || exit 2
  [ ! -e "$TEST_ROOT/retried" ] || exit 0
  : >"$TEST_ROOT/retried"
fi
printf '%s\n%s\n%s\n' "$TEST_CANDIDATE" "$TEST_HASH" "$TEST_RELEASE" >"$TEST_ROOT/control"
exit 77
SH
cat >"$scratch/updates/next" <<'SH'
#!/bin/sh
printf '%s\n' "${JMODGUARD_LAUNCHER_RELEASE:-}${JMODGUARD_LAUNCHER_FAILED:+ marked as failed}" >>"$TEST_ROOT/candidate-ran"
exit 42
SH
chmod 700 "$scratch/baked" "$scratch/updates/next"
cp -p "$scratch/updates/next" "$scratch/outside"
hash="$(sha256sum "$scratch/outside" | cut -d' ' -f1)"

hand_off() { # hand_off EXPECTED_STATUS CANDIDATE HASH
  local status=0
  TEST_ROOT="$scratch" TEST_RELEASE="$release" TEST_CANDIDATE="$2" TEST_HASH="$3" \
    timeout --foreground --kill-after=2s 10s /bin/sh "$scratch/bootstrap" || status=$?
  [ "$status" -eq "$1" ] || { echo "bootstrap exited $status, not $1, for $2 with hash $3" >&2; exit 1; }
}
hand_off 77 "$scratch/updates/next" "$(printf '%064d' 0)"
hand_off 77 "$scratch/outside" "$hash"
[ ! -e "$scratch/candidate-ran" ] || { echo 'bootstrap executed an ineligible launcher' >&2; exit 1; }
hand_off 0 "$scratch/updates/next" "$hash"
[ "$(cat "$scratch/candidate-ran")" = "$release"$'\n'"$release" ] \
  || { echo 'both starts of the replacement launcher must get its release ID and no failure marker' >&2; exit 1; }
echo 'bootstrap-container-test: ok'
