#!/usr/bin/env bash
# A failing gate must fail preflight. The gates are stubs on PATH; the real
# preflight and its helpers run in this checkout.
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
fixture="$(mktemp -d "${TMPDIR:-/tmp}/jmodguard-ci-preflight-test.XXXXXX")"
trap 'rm -rf "$fixture"' EXIT

fail() {
  echo "ci-preflight test: $*" >&2
  exit 1
}

mkdir "$fixture/bin"
printf '#!/bin/bash\nexit 0\n' >"$fixture/bin/cargo-nextest"
cat >"$fixture/bin/bun" <<'SH'
#!/bin/bash
if [ "$1" = --version ]; then echo 1.5.0; fi
SH
cat >"$fixture/bin/node" <<'SH'
#!/bin/bash
case "$1" in
  -p) echo 26 ;;
  --test) [ "${JMODGUARD_TEST_SHARD:-}" != "${FAIL_SHARD:-none}" ] || exit 9 ;;
esac
SH
cat >"$fixture/bin/cargo" <<'SH'
#!/bin/bash
case "$*" in
  'nextest run --help') echo --config-file ;;
  'nextest run --locked '*' --no-default-features'*) exit "${NEXTEST_RC:-0}" ;;
  'update --workspace --locked') exit "${UPDATE_RC:-0}" ;;
  nextest*|update*) exit 2 ;;
esac
SH
chmod +x "$fixture/bin/"*

expect_exit() {
  local expected="$1" group="$2" rc=0
  shift 2
  env PATH="$fixture/bin:$PATH" "$@" bash "$root/scripts/ci-preflight.sh" --only "$group" \
    >"$fixture/preflight.log" 2>&1 || rc=$?
  [ "$rc" -eq "$expected" ] || { cat "$fixture/preflight.log" >&2; fail "$group ($*): expected exit $expected, got $rc"; }
}

expect_exit 0 api-no-default NEXTEST_RC=0
expect_exit 101 api-no-default NEXTEST_RC=101
expect_exit 73 supply-chain UPDATE_RC=73
# Frontend shards run in the background, and the first one fails here.
shards=(JMODGUARD_FRONTEND_MODE=state "JMODGUARD_FRONTEND_STATE_SHARD_LIST=1/2,2/2")
expect_exit 0 frontend "${shards[@]}"
expect_exit 9 frontend "${shards[@]}" FAIL_SHARD=1/2

# A downloaded tool with the wrong checksum must not be installed.
tar -czf "$fixture/tool.tgz" -C "$fixture/bin" cargo
# shellcheck source=scripts/ci-ensure-cargo-tool.sh
source "$root/scripts/ci-ensure-cargo-tool.sh"
rc=0
download_and_extract_prebuilt_cargo_tool cargo tool 1.0 "$fixture/tools" "file://$fixture/tool.tgz" \
  "$(printf '%064d' 0)" cargo >"$fixture/download.log" 2>&1 || rc=$?
if [ "$rc" -ne 1 ] || [ -e "$fixture/tools/bin/cargo" ]; then
  cat "$fixture/download.log" >&2
  fail "wrong checksum: expected exit 1 and no install, got $rc"
fi

bash "$root/scripts/ci-preflight.sh" --audit-expiry-self-check
echo 'ci-preflight test: ok'
