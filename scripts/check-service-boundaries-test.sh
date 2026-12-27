#!/usr/bin/env bash
# Prove that scripts/check-service-boundaries.sh accepts the current tree and
# that each guard rejects a real violation instead of passing vacuously.
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
fixture="$(mktemp -d "${TMPDIR:-/tmp}/jmodguard-boundaries-test.XXXXXX")"
trap 'rm -rf "$fixture"' EXIT

fail() {
  echo "check-service-boundaries-test: $*" >&2
  exit 1
}

template="$fixture/template"
project="$fixture/project"
bin_dir="$fixture/bin"
smoke=crates/integration-tests/tests/remote_database_smoke.rs
mkdir -p "$bin_dir" "$template/src" "$template/tests"

# Answer `cargo tree` offline.
cat >"$bin_dir/cargo" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
[[ "$1" == tree ]] || { echo "unexpected cargo invocation: $*" >&2; exit 1; }
while [[ "$1" != -p ]]; do shift; done
printf '%s v0.1.0\nanyhow v1.0.0\n' "$2"
if [[ "$2" == jmodguard-bot && -n "${BOUNDARY_TEST_BOT_DEP:-}" ]]; then
  printf '%s v0.1.0\n' "$BOUNDARY_TEST_BOT_DEP"
fi
SH
chmod +x "$bin_dir/cargo"

for rel in \
  scripts/check-service-boundaries.sh \
  Cargo.toml \
  clippy.toml \
  crates/{api,bot,runtime,updater,integration-tests}/Cargo.toml \
  crates/{api,bot}/clippy.toml \
  crates/api/src/web/mod.rs \
  crates/bot/src/{handlers,gateway_ban_persistence,state,main}.rs \
  "$smoke"
do
  mkdir -p "$template/$(dirname "$rel")"
  cp "$root/$rel" "$template/$rel"
done
printf 'pub fn ok() {}\n' >"$template/src/lib.rs"
git -C "$template" init -q

run_boundary_check() {
  (
    cd "$project"
    git add -A
    PATH="$bin_dir:$PATH" bash scripts/check-service-boundaries.sh 2>&1
  )
}

seed_project() {
  rm -rf "$project"
  cp -a "$template" "$project"
}

# Require the check to fail on the edited project with message $1.
rejects() {
  local output
  if output="$(run_boundary_check)"; then
    fail "accepted a violation; expected [$1]"
  fi
  grep -Fq -- "$1" <<<"$output" || fail "expected [$1], got: $output"
}

# Append $3 to file $2.
rejects_added() {
  seed_project
  printf '%s\n' "$3" >>"$project/$2"
  rejects "$1"
}

# Delete the lines of file $2 that contain $3.
rejects_removed() {
  seed_project
  grep -Fv -- "$3" "$template/$2" >"$project/$2"
  rejects "$1"
}

seed_project
baseline="$(run_boundary_check)" || fail "the current tree must pass: $baseline"
grep -Fq 'calls shared_remote()' <<<"$baseline" \
  || fail 'the remote smoke tests were not checked for shared_remote()'

rejects_added 'inner-allow check failed' \
  src/lib.rs '#![allow(clippy::unwrap_used)]'
rejects_added 'Bot state dependency in API: crates/api/src/leak.rs: jmodguard_bot::' \
  crates/api/src/leak.rs 'use jmodguard_bot::state;'
rejects_added 'Dashboard state dependency in bot: crates/bot/src/main.rs: jmodguard_api::' \
  crates/bot/src/main.rs 'use jmodguard_api::web;'
rejects_added 'Captured configuration outside the DB/API boundary: src/leak.rs' \
  src/leak.rs 'pub fn leak(_: crate::db::enrollments::ConfigurationScope) {}'
rejects_added 'Unexpected Clippy boundary-lint suppression (disallowed_types) in src/lib.rs:2' \
  src/lib.rs '#[expect(clippy::disallowed_types, reason = "bypass")]'
rejects_added 'crates/bot/Cargo.toml: crate-local lint override section not allowed' \
  crates/bot/Cargo.toml $'[lints.clippy]\ndisallowed_methods = "allow"'
rejects_removed 'Cargo.toml: missing allow_attributes in [workspace.lints.clippy]' \
  Cargo.toml allow_attributes
rejects_removed 'crates/api/clippy.toml must declare disallowed-methods:jmodguard::db::enrollments::enroll_guild' \
  crates/api/clippy.toml enroll_guild
rejects_removed 'Gateway guild_ban_addition must capture bot echo suppression' \
  crates/bot/src/handlers.rs consume_gateway_ban_echo
BOUNDARY_TEST_BOT_DEP=axum rejects_added 'jmodguard-bot: forbidden production dependencies: axum' \
  src/lib.rs ''

# Remote smoke tests share one database, so each must hold the lock.
rejects_added 'takes_no_lock must call shared_remote()' "$smoke" \
  $'#[tokio::test]\nasync fn takes_no_lock() {}'
rejects_added 'ignores_the_lock must call shared_remote()' "$smoke" \
  $'#[tokio::test]\nasync fn ignores_the_lock() {\n    let _ = shared_remote().await;\n}'
rejects_added 'drops_the_lock must call shared_remote()' "$smoke" \
  $'#[tokio::test]\nasync fn drops_the_lock() {\n    let shared = shared_remote().await;\n    drop(shared);\n}'

echo 'check-service-boundaries-test: current tree accepted and 13 violations rejected'
