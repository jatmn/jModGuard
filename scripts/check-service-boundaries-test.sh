#!/usr/bin/env bash
# End-to-end negative canary suite for scripts/check-service-boundaries.sh.
# Proves every boundary guard (inner-allow scanner, bot/API state separation,
# crate Clippy configs, suppression scanner, Cargo lint manifests, captured
# configuration scope, and dependency tree boundaries) rejects real violations
# instead of passing vacuously.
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
  "$template/crates/api/src/web" \
  "$template/crates/bot/src"

for rel in \
  scripts/check-service-boundaries.sh \
  Cargo.toml \
  crates/api/Cargo.toml \
  crates/bot/Cargo.toml \
  crates/api/clippy.toml \
  crates/bot/clippy.toml \
  crates/bot/src/handlers.rs \
  crates/bot/src/gateway_ban_persistence.rs \
  crates/bot/src/state.rs \
  crates/bot/src/main.rs
do
  cp "$root/$rel" "$template/$rel"
done
while IFS= read -r -d '' web_file; do
  base="$(basename "$web_file")"
  case "$base" in
    *_tests.rs|tests.rs) continue ;;
  esac
  rel="${web_file#"$root"/}"
  mkdir -p "$(dirname "$template/$rel")"
  cp "$web_file" "$template/$rel"
done < <(find "$root/crates/api/src/web" -name '*.rs' -print0 | sort -z)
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

# 17. Adding an untyped Json<Value> handler to a 0-cap typed web module must fail.
seed_project
cat >>"$project/crates/api/src/web/server_names.rs" <<'RS'

pub async fn untyped_regression() -> ApiResult<Json<serde_json::Value>> {
    todo!()
}
RS
expect_reject 'untyped handler in clean web module' 'Untyped Json<Value> response ratchet exceeded in crates/api/src/web/server_names.rs (1 > cap 0)'

# 18. Adding a new web module with aliased Value/Reply returning Json<Value> must fail.
seed_project
cat >"$project/crates/api/src/web/new_route.rs" <<'RS'
use serde_json::Value as DynVal;
type LocalReply<E> = Result<Json<DynVal>, E>;
pub async fn new_untyped() -> LocalReply<ApiError> {
    todo!()
}
RS
expect_reject 'new web module with aliased untyped Reply' 'Untyped Json<Value> response ratchet exceeded in crates/api/src/web/new_route.rs (1 > cap 0)'

# 19. Exceeding a legacy web module's untyped Json<Value> cap must fail.
seed_project
cat >>"$project/crates/api/src/web/directory.rs" <<'RS'

pub async fn extra_untyped() -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    todo!()
}
RS
expect_reject 'legacy web module exceeding cap' 'Untyped Json<Value> response ratchet exceeded in crates/api/src/web/directory.rs (2 > cap 1)'

# 20. Lowering a legacy web module's untyped count without tightening its cap must fail.
seed_project
awk '{ gsub(/Result<Json<Value>, \(StatusCode, Json<Value>\)>/, "Result<Json<DirectoryResponse>, (StatusCode, Json<Value>)>"); print }' \
  "$project/crates/api/src/web/directory.rs" >"$project/crates/api/src/web/directory.rs.tmp"
mv "$project/crates/api/src/web/directory.rs.tmp" "$project/crates/api/src/web/directory.rs"
expect_reject 'loose cap after migrating legacy handler' 'Untyped Json<Value> response count dropped in crates/api/src/web/directory.rs (0 < cap 1)'

# 21. Deleting a legacy web module without removing its cap entry must fail.
seed_project
rm -f "$project/crates/api/src/web/directory.rs"
expect_reject 'stale cap entry for missing web file' 'Stale untyped Json<Value> cap entry for missing file: crates/api/src/web/directory.rs'

# 22. Constructing Json(json!(...)) inside an impl IntoResponse / Response body must fail.
seed_project
cat >>"$project/crates/api/src/web/server_names.rs" <<'RS'

pub async fn sneaky_body() -> impl IntoResponse {
    Json(serde_json::json!({ "ok": true })).into_response()
}
RS
expect_reject 'untyped Json body in impl IntoResponse handler' 'Untyped Json<Value> response ratchet exceeded in crates/api/src/web/server_names.rs (1 > cap 0)'

# 23. Passing Value to a generic Result<Json<T>, E> wrapper alias must fail.
seed_project
cat >>"$project/crates/api/src/web/server_names.rs" <<'RS'

type JsonResult<T> = Result<Json<T>, ApiError>;
pub async fn sneaky_generic() -> JsonResult<serde_json::Value> {
    todo!()
}
RS
expect_reject 'generic Result<Json<T>, E> alias instantiated with Value' 'Untyped Json<Value> response ratchet exceeded in crates/api/src/web/server_names.rs (1 > cap 0)'

# 24. Importing an untyped response alias from another web module must fail.
seed_project
cat >>"$project/crates/api/src/web/directory.rs" <<'RS'

pub(super) type SharedUntyped = Result<Json<Value>, ApiError>;
RS
cat >>"$project/crates/api/src/web/server_names.rs" <<'RS'

use super::directory::SharedUntyped;
pub async fn via_cross_file_alias() -> SharedUntyped {
    todo!()
}
RS
expect_reject 'cross-file imported untyped response alias' 'Untyped Json<Value> response ratchet exceeded in crates/api/src/web/server_names.rs (1 > cap 0)'

# 25. A production module named *_tests.rs (without #[cfg(test)]) must not bypass scanning.
seed_project
printf '\nmod fake_tests;\n' >>"$project/crates/api/src/web/mod.rs"
cat >"$project/crates/api/src/web/fake_tests.rs" <<'RS'
pub async fn sneaky_prod() -> ApiResult<Json<serde_json::Value>> {
    todo!()
}
RS
expect_reject 'production *_tests.rs module without #[cfg(test)]' 'Untyped Json<Value> response ratchet exceeded in crates/api/src/web/fake_tests.rs (1 > cap 0)'

# 26. A private synchronous route handler returning (StatusCode, Json<Value>) must fail.
seed_project
cat >>"$project/crates/api/src/web/server_names.rs" <<'RS'

fn sync_handler() -> (StatusCode, Json<serde_json::Value>) {
    todo!()
}
RS
expect_reject 'private sync handler returning (StatusCode, Json<Value>)' 'Untyped Json<Value> response ratchet exceeded in crates/api/src/web/server_names.rs (1 > cap 0)'

echo 'check-service-boundaries-test: 26 negative canaries and clean baseline verified'
