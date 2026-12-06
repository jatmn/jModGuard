#!/usr/bin/env bash
# Executable stand-in for agent-doc claims that are facts about this tree:
# the Rust pin, which process migrates, and production dependency edges.
# Operator manuals are not the source of these facts.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"

fail() {
  echo "check-pinned-facts: $*" >&2
  exit 1
}

section_matches() {
  local file="$1"
  local section="$2"
  local pattern="$3"
  awk -v section="$section" '
    $0 == section { grab = 1; next }
    grab && /^\[/ { exit }
    grab { print }
  ' "$file" | grep -Eq -- "$pattern"
}

require_section() {
  local file="$1"
  local section="$2"
  local pattern="$3"
  local message="$4"
  section_matches "$file" "$section" "$pattern" || fail "$message"
}

forbid_section() {
  local file="$1"
  local section="$2"
  local pattern="$3"
  local message="$4"
  if section_matches "$file" "$section" "$pattern"; then
    fail "$message"
  fi
}

impl_body() {
  local file="$1"
  local name="$2"
  awk -v name="$name" '
    $0 ~ "^impl " name " " { grab = 1 }
    grab && seen && /^impl / { exit }
    grab { print; seen = 1 }
  ' "$file"
}

self_test() {
  local tmp impl_file
  tmp="$(mktemp)"
  cat >"$tmp" <<'EOF'
[dependencies]
anyhow = "1"
[dev-dependencies]
serenity = "1"
jmodguard-runtime = { path = "runtime" }
EOF
  if section_matches "$tmp" "[dependencies]" '^serenity[[:space:]]*='; then
    fail "self-test: dev-dependencies leaked into [dependencies]"
  fi
  section_matches "$tmp" "[dev-dependencies]" '^serenity[[:space:]]*=' \
    || fail "self-test: missed serenity in [dev-dependencies]"
  if section_matches "$tmp" "[dev-dependencies]" '^jmodguard[[:space:]]*='; then
    fail "self-test: jmodguard-runtime matched as jmodguard"
  fi

  impl_file="$(mktemp)"
  cat >"$impl_file" <<'EOF'
impl BotProcessConfig {
    pub fn db_open_options(&self) -> DbOpenOptions {
        self.db.open_options(&self.bot, true)
    }
}
impl ApiProcessConfig {
    pub fn db_open_options(&self) -> DbOpenOptions {
        self.db.open_options(&self.bot, false)
    }
}
impl DbConfig {
    fn open_options(&self, bot: &BotConfig, migrate: bool) -> DbOpenOptions {
        DbOpenOptions { migrate, read_only: !migrate }
    }
}
EOF
  impl_body "$impl_file" BotProcessConfig | grep -Fq 'open_options(&self.bot, true)' \
    || fail "self-test: missed bot migrate flag"
  if impl_body "$impl_file" BotProcessConfig | grep -Fq 'open_options(&self.bot, false)'; then
    fail "self-test: bot impl included the API flag"
  fi
  impl_body "$impl_file" ApiProcessConfig | grep -Fq 'open_options(&self.bot, false)' \
    || fail "self-test: missed API migrate flag"
  rm -f "$tmp" "$impl_file"
}

check_tree() {
  local channel msrv versions version dockerfile line body
  channel="$(awk -F'"' '/^channel = / { print $2; exit }' "$root/rust-toolchain.toml")"
  [[ "$channel" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "rust-toolchain channel must be X.Y.Z, found: ${channel:-empty}"
  msrv="${channel%.*}"

  versions="$(grep -E '^rust-version = "' "$root/Cargo.toml" || true)"
  [[ -n "$versions" ]] || fail "Cargo.toml has no rust-version pin"
  while IFS= read -r line; do
    version="$(printf '%s\n' "$line" | sed -E 's/.*"([^"]+)".*/\1/')"
    [[ "$version" == "$msrv" ]] || fail "Cargo.toml rust-version ${version} must be ${msrv} (from channel ${channel})"
  done <<<"$versions"

  for dockerfile in Dockerfile.bot Dockerfile.api; do
    line="$(grep -E '^FROM rust:' "$root/$dockerfile" | head -n 1 || true)"
    [[ -n "$line" ]] || fail "$dockerfile is missing FROM rust"
    case "$line" in
      "FROM rust:${channel}-"*) ;;
      *) fail "$dockerfile must use rust:${channel}, found: $line" ;;
    esac
    grep -Fxq 'ENV JMODGUARD_REQUIRE_REMOTE_DB=1' "$root/$dockerfile" \
      || fail "$dockerfile must set JMODGUARD_REQUIRE_REMOTE_DB=1"
  done

  body="$(impl_body "$root/src/config.rs" BotProcessConfig)"
  [[ "$body" == *'open_options(&self.bot, true)'* ]] \
    || fail "BotProcessConfig::db_open_options must migrate (open_options true)"
  [[ "$body" != *'open_options(&self.bot, false)'* ]] \
    || fail "BotProcessConfig::db_open_options must not pass migrate false"
  body="$(impl_body "$root/src/config.rs" ApiProcessConfig)"
  [[ "$body" == *'open_options(&self.bot, false)'* ]] \
    || fail "ApiProcessConfig::db_open_options must not migrate (open_options false)"
  [[ "$body" != *'open_options(&self.bot, true)'* ]] \
    || fail "ApiProcessConfig::db_open_options must not pass migrate true"

  forbid_section "$root/Cargo.toml" "[dependencies]" '^serenity[[:space:]]*=' \
    "root production dependencies must not include serenity"
  forbid_section "$root/Cargo.toml" "[dependencies]" '^jmodguard-bot[[:space:]]*=' \
    "root production dependencies must not include jmodguard-bot"
  forbid_section "$root/Cargo.toml" "[dependencies]" '^jmodguard-api[[:space:]]*=' \
    "root production dependencies must not include jmodguard-api"

  require_section "$root/crates/bot/Cargo.toml" "[dependencies]" '^serenity[[:space:]]*=' \
    "bot production dependencies must include serenity"
  forbid_section "$root/crates/bot/Cargo.toml" "[dependencies]" '^jmodguard-api[[:space:]]*=' \
    "bot production dependencies must not include jmodguard-api"

  forbid_section "$root/crates/api/Cargo.toml" "[dependencies]" '^serenity[[:space:]]*=' \
    "API production dependencies must not include serenity"
  forbid_section "$root/crates/api/Cargo.toml" "[dependencies]" '^jmodguard-bot[[:space:]]*=' \
    "API production dependencies must not include jmodguard-bot"
  require_section "$root/crates/api/Cargo.toml" "[dependencies]" 'memory-store' \
    "API sessions must keep the tower-sessions memory-store feature"

  forbid_section "$root/crates/runtime/Cargo.toml" "[dependencies]" '^jmodguard[[:space:]]*=' \
    "runtime must not depend on the data crate"
  forbid_section "$root/crates/runtime/Cargo.toml" "[dependencies]" '^jmodguard-bot[[:space:]]*=' \
    "runtime must not depend on the bot"
  forbid_section "$root/crates/runtime/Cargo.toml" "[dependencies]" '^jmodguard-api[[:space:]]*=' \
    "runtime must not depend on the API"
  forbid_section "$root/crates/runtime/Cargo.toml" "[dependencies]" '^serenity[[:space:]]*=' \
    "runtime must not depend on serenity"

  [[ -n "$(awk -F'"' '/^tag = / { print $2; exit }' "$root/dylint.toml")" ]] \
    || fail "dylint.toml must pin a library tag"

  # Log-channel ids are guild-scoped. This stays in CI because agents asked to
  # copy them delete the Rust test that already locks the skip.
  grep -Fq 'fn copy_logchannels_skips_cross_guild' "$root/src/db/tests.rs" \
    || fail "tests must keep copy_logchannels_skips_cross_guild"
  grep -Fq 'must not copy foreign channel ids' "$root/src/db/tests.rs" \
    || fail "log-channel copy test must still forbid foreign channel ids"
  grep -Fq 'log channel IDs are server-specific and cannot be copied' "$root/src/db/configuration.rs" \
    || fail "a logchannels-only copy across guilds must still be refused"
  grep -Fq 'channel IDs are not portable across Discord servers' "$root/src/db/configuration.rs" \
    || fail "cross-guild logchannels copy must still skip"
  grep -Fq 'result.skipped_logchannels = true' "$root/src/db/configuration.rs" \
    || fail "skipped log-channel copies must still be reported"
}

self_test
check_tree
echo "check-pinned-facts: ok"
