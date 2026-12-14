#!/usr/bin/env bash
# End-to-end negative canary suite for scripts/check-service-boundaries.sh.
# Proves every boundary guard (inner-allow scanner, bot/API state separation,
# crate Clippy configs, suppression scanner, Cargo lint manifests, captured
# configuration scope, dependency tree boundaries, and the remote smoke
# shared_remote() lock, which must be awaited and held) rejects real
# violations instead of passing vacuously.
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
mkdir -p "$bin_dir"

# Lightweight cargo stub answering `cargo tree` so canaries run offline in ~1s.
cat >"$bin_dir/cargo" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" == tree ]]; then
  pkg=""
  for ((i = 2; i <= $#; i++)); do
    if [[ "${!i}" == "-p" ]]; then
      next=$((i + 1))
      pkg="${!next}"
      break
    fi
  done
  printf '%s v0.1.0\nanyhow v1.0.0\n' "$pkg"
  if [[ -n "${BOUNDARY_TEST_EXTRA_DEP:-}" && "$pkg" == "${BOUNDARY_TEST_EXTRA_DEP_PKG:-}" ]]; then
    printf '%s v0.1.0\n' "$BOUNDARY_TEST_EXTRA_DEP"
  fi
  exit 0
fi
echo "unexpected cargo invocation: $*" >&2
exit 1
SH
chmod +x "$bin_dir/cargo"

mkdir -p \
  "$template/scripts" \
  "$template/src" \
  "$template/tests" \
  "$template/crates/api/src/web" \
  "$template/crates/bot/src" \
  "$template/crates/runtime" \
  "$template/crates/updater" \
  "$template/crates/integration-tests"

for rel in \
  scripts/check-service-boundaries.sh \
  Cargo.toml \
  clippy.toml \
  crates/api/Cargo.toml \
  crates/bot/Cargo.toml \
  crates/runtime/Cargo.toml \
  crates/updater/Cargo.toml \
  crates/integration-tests/Cargo.toml \
  crates/api/clippy.toml \
  crates/bot/clippy.toml \
  crates/api/src/web/mod.rs \
  crates/bot/src/handlers.rs \
  crates/bot/src/gateway_ban_persistence.rs \
  crates/bot/src/state.rs \
  crates/bot/src/main.rs
do
  cp "$root/$rel" "$template/$rel"
done
printf 'pub fn ok() {}\n' >"$template/src/lib.rs"
git -C "$template" init -q
git -C "$template" add -A

seed_project() {
  rm -rf "$project"
  cp -a "$template" "$project"
}

run_boundary_check() {
  (
    cd "$project"
    PATH="$bin_dir:$PATH" "$@" bash scripts/check-service-boundaries.sh
  )
}

expect_reject() {
  local label="$1"
  local expected_msg="$2"
  shift 2
  local output rc
  set +e
  output="$(run_boundary_check "$@" 2>&1)"
  rc=$?
  set -e
  if [[ "$rc" -eq 0 ]]; then
    printf '%s\n' "$output" >&2
    fail "$label: expected failure, but check-service-boundaries.sh passed"
  fi
  if ! grep -Fq -- "$expected_msg" <<<"$output"; then
    printf '%s\n' "$output" >&2
    fail "$label: expected error containing [$expected_msg]"
  fi
}

# 0. Clean baseline must pass end-to-end.
seed_project
if ! baseline_out="$(run_boundary_check 2>&1)"; then
  printf '%s\n' "$baseline_out" >&2
  fail 'clean baseline fixture must pass check-service-boundaries.sh'
fi

# 1. Inner #![allow(...)] in workspace Rust source must fail.
seed_project
printf '#![allow(clippy::unwrap_used)]\npub fn ok() {}\n' >"$project/src/lib.rs"
expect_reject 'inner #![allow]' 'inner-allow check failed'

# 2. Raw/conditional #![cfg_attr(..., r#allow(...))] in workspace Rust source must fail.
seed_project
printf '#![cfg_attr(unix, r#allow(clippy::unwrap_used))]\npub fn ok() {}\n' >"$project/src/lib.rs"
expect_reject 'conditional inner r#allow' 'inner-allow check failed'

# 3. Bot runtime state reference inside API crate must fail.
seed_project
printf 'use jmodguard_bot::state;\npub fn leak() { let _ = state::BotState::default; }\n' >"$project/crates/api/src/leak.rs"
git -C "$project" add crates/api/src/leak.rs
expect_reject 'bot state dependency in API' 'Bot state dependency in API: crates/api/src/leak.rs: jmodguard_bot::'

# 4. Dashboard state reference inside bot crate must fail.
seed_project
printf '\nuse jmodguard_api::web;\n' >>"$project/crates/bot/src/main.rs"
expect_reject 'dashboard state dependency in bot' 'Dashboard state dependency in bot: crates/bot/src/main.rs: jmodguard_api::'

# 5. Removing a required disallowed-methods entry from crates/api/clippy.toml must fail.
seed_project
grep -Fv 'enroll_guild' "$project/crates/api/clippy.toml" >"$project/crates/api/clippy.toml.tmp"
mv "$project/crates/api/clippy.toml.tmp" "$project/crates/api/clippy.toml"
expect_reject 'missing API clippy.toml entry' 'crates/api/clippy.toml must declare disallowed-methods:jmodguard::db::enrollments::enroll_guild'

# 6. Removing a required disallowed-types entry from crates/bot/clippy.toml must fail.
seed_project
grep -Fv 'ConfigurationScope' "$project/crates/bot/clippy.toml" >"$project/crates/bot/clippy.toml.tmp"
mv "$project/crates/bot/clippy.toml.tmp" "$project/crates/bot/clippy.toml"
expect_reject 'missing bot clippy.toml entry' 'crates/bot/clippy.toml must declare disallowed-types:jmodguard::db::enrollments::ConfigurationScope'

# 7. Group suppression #[expect(clippy::restriction)] in API source must fail.
seed_project
printf '#[expect(clippy::restriction)]\npub fn bypass() {}\n' >"$project/crates/api/src/bypass.rs"
git -C "$project" add crates/api/src/bypass.rs
expect_reject 'clippy::restriction suppression in API' 'Unexpected Clippy boundary-lint suppression (clippy_group) in crates/api/src/bypass.rs:1'

# 8. Unapproved disallowed_methods suppression in crates/api/src/web/mod.rs must fail.
seed_project
cat >>"$project/crates/api/src/web/mod.rs" <<'RS'

#[expect(clippy::disallowed_methods, reason = "fake")]
fn fake_bypass() {}
RS
expect_reject 'unapproved disallowed_methods suppression in web/mod.rs' 'Unexpected Clippy boundary-lint suppression (disallowed_methods) in crates/api/src/web/mod.rs:'

# 9. Weakening disallowed_methods to "allow" in workspace Cargo.toml must fail.
seed_project
awk '
  /^\[workspace\.lints\.clippy\]$/ { print; print "disallowed_methods = \"allow\""; next }
  { print }
' "$project/Cargo.toml" >"$project/Cargo.toml.tmp"
mv "$project/Cargo.toml.tmp" "$project/Cargo.toml"
expect_reject 'workspace Cargo.toml disallowed_methods = allow' 'Cargo.toml: forbidden allow level'

# 10. Crate-local [lints.clippy] override in crates/bot/Cargo.toml must fail.
seed_project
printf '\n[lints.clippy]\ndisallowed_methods = "allow"\n' >>"$project/crates/bot/Cargo.toml"
expect_reject 'crate-local [lints.clippy] in bot Cargo.toml' 'crates/bot/Cargo.toml: crate-local lint override section not allowed'

# 11. Captured configuration reference outside src/db/ must fail.
seed_project
printf 'pub fn leak(_: crate::db::enrollments::ConfigurationScope) {}\n' >"$project/src/leak.rs"
git -C "$project" add src/leak.rs
expect_reject 'captured config outside src/db' 'Captured configuration outside the DB/API boundary: src/leak.rs'

# 12. Forbidden production dependency in cargo tree must fail.
seed_project
expect_reject 'forbidden axum dep in bot' 'jmodguard-bot: forbidden production dependencies: axum' \
  env BOUNDARY_TEST_EXTRA_DEP_PKG=jmodguard-bot BOUNDARY_TEST_EXTRA_DEP=axum

# 13. Removing gateway ban echo capture in handlers.rs must fail.
seed_project
grep -Fv 'consume_gateway_ban_echo' "$project/crates/bot/src/handlers.rs" >"$project/crates/bot/src/handlers.rs.tmp"
mv "$project/crates/bot/src/handlers.rs.tmp" "$project/crates/bot/src/handlers.rs"
expect_reject 'missing gateway ban echo capture' 'Gateway guild_ban_addition must capture bot echo suppression'

# 14. Intervening await between echo.resolve() and RetainedDelivery::save in receive_ban must fail.
seed_project
awk '
  /let echo = echo\.resolve\(\);/ { print; print "        tokio::task::yield_now().await;"; next }
  { print }
' "$project/crates/bot/src/gateway_ban_persistence.rs" >"$project/crates/bot/src/gateway_ban_persistence.rs.tmp"
mv "$project/crates/bot/src/gateway_ban_persistence.rs.tmp" "$project/crates/bot/src/gateway_ban_persistence.rs"
expect_reject 'intervening await in receive_ban' 'Retained ban owner must resolve ownership after initial waits and save its immutable external case'

# 15. Dropping record_selected_case from gateway_ban_persistence::apply must fail.
seed_project
grep -Fv '.record_selected_case(delivery.enrollment.clone(), case)' "$project/crates/bot/src/gateway_ban_persistence.rs" >"$project/crates/bot/src/gateway_ban_persistence.rs.tmp"
mv "$project/crates/bot/src/gateway_ban_persistence.rs.tmp" "$project/crates/bot/src/gateway_ban_persistence.rs"
expect_reject 'missing record_selected_case in apply' 'Saved gateway deliveries must record their original selected case'

# 16. Removing allow_attributes from [workspace.lints.clippy] in Cargo.toml must fail.
seed_project
grep -Fv 'allow_attributes' "$project/Cargo.toml" >"$project/Cargo.toml.tmp"
mv "$project/Cargo.toml.tmp" "$project/Cargo.toml"
expect_reject 'missing workspace allow_attributes' 'Cargo.toml: missing allow_attributes in [workspace.lints.clippy]'

# 17. Removing std::sync::Mutex from root clippy.toml must fail.
seed_project
grep -Fv 'std::sync::Mutex' "$project/clippy.toml" >"$project/clippy.toml.tmp"
mv "$project/clippy.toml.tmp" "$project/clippy.toml"
expect_reject 'missing root clippy.toml std::sync::Mutex' 'clippy.toml must declare disallowed-types:std::sync::Mutex'

# 18. Suppressing disallowed_types in core src/ must fail.
seed_project
printf '#[expect(clippy::disallowed_types, reason = "bypass")]\npub fn bypass() {}\n' >"$project/src/lib.rs"
expect_reject 'disallowed_types suppression in core src' 'Unexpected Clippy boundary-lint suppression (disallowed_types) in src/lib.rs:1'

# 19. The real remote smoke tests call shared_remote() in each #[tokio::test].
seed_project
mkdir -p "$project/crates/integration-tests/tests"
cp "$root/crates/integration-tests/tests/remote_database_smoke.rs" \
  "$project/crates/integration-tests/tests/remote_database_smoke.rs"
if ! real_out="$(run_boundary_check 2>&1)"; then
  printf '%s\n' "$real_out" >&2
  fail 'real remote_database_smoke.rs must pass the shared_remote() lock check'
fi
if ! grep -Fq 'calls shared_remote()' <<<"$real_out"; then
  printf '%s\n' "$real_out" >&2
  fail 'real remote_database_smoke.rs was not checked for shared_remote()'
fi

# 20. The approval tests from the remote smoke file must be named when their
# shared_remote() calls are removed and the other tests still hold the lock.
seed_project
mkdir -p "$project/crates/integration-tests/tests"
awk '
  /^async fn server_approval_binds_an_unapproved_remote_membership\(/ { drop = 1 }
  /^async fn server_approval_requires_application_on_the_remote_writer\(/ { drop = 1 }
  /^#\[tokio::test/ { drop = 0 }
  /^async fn / && $0 !~ /^async fn server_approval_(binds_an_unapproved_remote_membership|requires_application_on_the_remote_writer)\(/ { drop = 0 }
  /^fn / { drop = 0 }
  drop && /shared_remote\(\)/ { next }
  { print }
' "$root/crates/integration-tests/tests/remote_database_smoke.rs" \
  >"$project/crates/integration-tests/tests/remote_database_smoke.rs"
set +e
stripped_out="$(run_boundary_check 2>&1)"
stripped_rc=$?
set -e
if [[ "$stripped_rc" -eq 0 ]]; then
  printf '%s\n' "$stripped_out" >&2
  fail 'approval tests without shared_remote() must fail the lock check'
fi
for name in \
  server_approval_binds_an_unapproved_remote_membership \
  server_approval_requires_application_on_the_remote_writer
do
  if ! grep -Fq "$name must call shared_remote()" <<<"$stripped_out"; then
    printf '%s\n' "$stripped_out" >&2
    fail "lock check missed $name"
  fi
done
if grep -Fq 'system_admin_revocation_is_visible_across_remote_connections must call shared_remote()' <<<"$stripped_out"; then
  printf '%s\n' "$stripped_out" >&2
  fail 'lock check flagged a test that still calls shared_remote()'
fi

write_smoke() {
  mkdir -p "$project/crates/integration-tests/tests"
  cat >"$project/crates/integration-tests/tests/remote_database_smoke.rs"
}

expect_named_lock_miss() {
  local label="$1"
  local absent_csv="$2"
  shift 2
  local output rc name absent rest
  set +e
  output="$(run_boundary_check 2>&1)"
  rc=$?
  set -e
  if [[ "$rc" -eq 0 ]]; then
    printf '%s\n' "$output" >&2
    fail "$label: lock check passed"
  fi
  for name in "$@"; do
    if ! grep -Fq "$name must call shared_remote()" <<<"$output"; then
      printf '%s\n' "$output" >&2
      fail "$label: lock check missed $name"
    fi
  done
  rest="${absent_csv},"
  while [[ "$rest" == *,* ]]; do
    absent="${rest%%,*}"
    rest="${rest#*,}"
    if [[ -z "$absent" ]]; then
      continue
    fi
    if grep -Fq "$absent must call shared_remote()" <<<"$output"; then
      printf '%s\n' "$output" >&2
      fail "$label: lock check flagged $absent"
    fi
  done
}

# 21. A one-character char literal must not hide a later test that skips the lock.
seed_project
write_smoke <<'RS'
#[tokio::test]
async fn holds_before_char() {
    let _shared = shared_remote().await;
}
fn punctuation() {
    let _c = 'x';
    let _n = '0';
    let _byte = b'x';
}
#[tokio::test]
async fn unlocked_after_char_literal() {
    let _x = 1;
}
RS
expect_named_lock_miss 'char literal hides a later test' holds_before_char unlocked_after_char_literal

# 22. A #[tokio::test] inside a module must take the lock too.
seed_project
write_smoke <<'RS'
#[tokio::test]
async fn holds_at_top() {
    let _shared = shared_remote().await;
}
mod nested {
    #[tokio::test]
    async fn unlocked_inside_module() {
        let _x = 1;
    }
}
RS
expect_named_lock_miss 'module test skips the lock' holds_at_top unlocked_inside_module

# 23. The guard counts only when a named binding awaits it and is not dropped.
seed_project
write_smoke <<'RS'
#[tokio::test]
async fn drops_the_guard() {
    let _shared = shared_remote().await;
    drop(_shared);
}
#[tokio::test]
async fn await_without_binding() {
    shared_remote().await;
}
#[tokio::test]
async fn macro_only() {
    let _s = stringify!(shared_remote());
}
#[tokio::test]
async fn let_underscore() {
    let _ = shared_remote().await;
}
#[tokio::test]
async fn holds() {
    let _shared = shared_remote().await;
}
RS
expect_named_lock_miss 'unheld shared_remote() counts as locked' holds \
  drops_the_guard await_without_binding macro_only let_underscore

# 24. A nested block comment must not hide an unlocked test or invent one.
seed_project
write_smoke <<'RS'
#[tokio::test]
async fn unlocked_after_nested_comment() {
    /* outer /* inner */
    let _shared = shared_remote().await;
    */
}
/* outer /* inner */
#[tokio::test]
async fn commented_unlocked() {
}
*/
#[tokio::test]
async fn holds_after_nested_comment() {
    let _shared = shared_remote().await;
}
RS
expect_named_lock_miss 'nested comment hides the lock' \
  holds_after_nested_comment,commented_unlocked \
  unlocked_after_nested_comment

# 25. A byte raw string must not desynchronize the scan.
seed_project
write_smoke <<'RS'
fn earlier() {
    let _b = br#" " #[tokio::test] async fn commented_in_bytes() {} shared_remote() "#;
    let _q = b" \" #[tokio::test] async fn commented_in_bstring() {} ";
}
#[tokio::test]
async fn unlocked_after_byte_raw() {
    let _x = 1;
}
#[tokio::test]
async fn holds_after_byte_raw() {
    let _shared = shared_remote().await;
}
RS
expect_named_lock_miss 'byte raw string hides a later test' \
  holds_after_byte_raw,commented_in_bytes,commented_in_bstring \
  unlocked_after_byte_raw

# 26. Spaced attributes and cfg_attr still name a tokio test.
seed_project
write_smoke <<'RS'
#[ tokio :: test ]
async fn unlocked_spaced_attr() {
}
#[cfg_attr(all(), tokio::test)]
async fn unlocked_cfg_attr() {
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn holds_plain_attr() {
    let _shared = shared_remote().await;
}
RS
expect_named_lock_miss 'alternate tokio test attributes are skipped' holds_plain_attr \
  unlocked_spaced_attr unlocked_cfg_attr

echo 'check-service-boundaries-test: 25 negative canaries, real remote smoke lock, and clean baseline verified'
