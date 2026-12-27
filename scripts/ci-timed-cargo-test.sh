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
# Without an init process, a killed child stays behind as a zombie.
case "$(ps -o stat= -p "$child_pid")" in
  '' | Z*) ;;
  *) fail "hung test: child $child_pid still alive after the timeout" ;;
esac

# A failing test must fail the run even though a later test passes. Nextest
# lanes use only the doctest runner.
mkdir -p "$fixture/probe/src"
cat >"$fixture/probe/Cargo.toml" <<'EOT'
[package]
name = "timed-runner-probe"
version = "0.1.0"
edition = "2021"

[workspace]
EOT
cat >"$fixture/probe/src/lib.rs" <<'RS'
/// ```
/// assert_ne!(std::env::var("TIMED_PROBE_FAIL").as_deref(), Ok("documented"));
/// ```
pub fn documented() {}

#[test]
fn a_fails() {
    assert_ne!(std::env::var("TIMED_PROBE_FAIL").as_deref(), Ok("a_fails"));
}

#[test]
fn b_passes() {}
RS
cd "$fixture/probe"
export CARGO_TARGET_DIR="$fixture/target"
for probe in 'run_timed_cargo_test_gnu a_fails' 'run_timed_cargo_test_doctests documented'; do
  for expected_rc in 0 101; do
    probe_rc=0
    # Only the named test fails, so no other failure can supply the status.
    if [ "$expected_rc" -ne 0 ]; then export TIMED_PROBE_FAIL="${probe#* }"; else unset TIMED_PROBE_FAIL; fi
    ("${probe% *}" -p timed-runner-probe) >"$fixture/probe.log" 2>&1 || probe_rc=$?
    [ "$probe_rc" -eq "$expected_rc" ] || { cat "$fixture/probe.log" >&2; fail "$probe: expected exit $expected_rc, got $probe_rc"; }
    grep -q "${probe#* }" "$fixture/probe.log" || fail "$probe: the test did not run"
  done
done

echo 'ci-timed-cargo-test: ok'
