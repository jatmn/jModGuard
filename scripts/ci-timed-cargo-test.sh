#!/usr/bin/env bash
# The per-test cargo runner must kill a hung test and report a failing one.
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
fixture="$(mktemp -d "${TMPDIR:-/tmp}/jmodguard-timed-cargo-test.XXXXXX")"
trap 'rm -rf "$fixture"' EXIT

# shellcheck source=scripts/ci-run-timed-cargo-test.sh
source "$root/scripts/ci-run-timed-cargo-test.sh"

fail() {
  printf 'ci-timed-cargo-test: %s\n' "$*" >&2
  exit 1
}

# A timed-out test must fail and take its child processes with it.
cat >"$fixture/hang.sh" <<'SH'
#!/bin/bash
exec >/dev/null 2>&1
( sleep 60 & echo "$!" >"$1" )
sleep 60
SH
hang_rc=0
JMODGUARD_TEST_TIMEOUT_SEC=1 run_with_test_timeout hang-probe bash "$fixture/hang.sh" "$fixture/child.pid" || hang_rc=$?
[ "$hang_rc" -eq 124 ] || fail "hung test: expected exit 124, got $hang_rc"
child_pid="$(cat "$fixture/child.pid")"
if kill -0 "$child_pid" 2>/dev/null; then
  fail "hung test: child $child_pid still alive after the timeout"
fi

# A failing test must fail the run even though a later test passes.
mkdir -p "$fixture/probe/src"
cat >"$fixture/probe/Cargo.toml" <<'EOT'
[package]
name = "timed-runner-probe"
version = "0.1.0"
edition = "2021"

[workspace]
EOT
cat >"$fixture/probe/src/lib.rs" <<'RS'
#[test]
fn a_fails() {
    assert!(std::env::var_os("TIMED_PROBE_FAIL").is_none(), "probe failure");
}

#[test]
fn b_passes() {}
RS
cd "$fixture/probe"
export CARGO_TARGET_DIR="$fixture/target"
for expected_rc in 0 101; do
  if [ "$expected_rc" -ne 0 ]; then export TIMED_PROBE_FAIL=1; fi
  probe_rc=0
  (run_timed_cargo_test_gnu -p timed-runner-probe) >"$fixture/probe.log" 2>&1 || probe_rc=$?
  [ "$probe_rc" -eq "$expected_rc" ] || { cat "$fixture/probe.log" >&2; fail "probe: expected exit $expected_rc, got $probe_rc"; }
  grep -q "a_fails" "$fixture/probe.log" || fail 'probe: the test did not run'
done

echo 'ci-timed-cargo-test: ok'
