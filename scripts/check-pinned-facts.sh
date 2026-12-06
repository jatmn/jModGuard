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

section_body() {
  local file="$1"
  local section="$2"
  awk -v section="$section" '
    $0 == section { grab = 1; next }
    grab && /^\[/ { exit }
    grab { print }
  ' "$file"
}

# grep -q in a pipefail pipeline returns success before awk finishes, so a
# large section makes awk die with SIGPIPE and the match is reported missing.
section_matches() {
  local file="$1"
  local section="$2"
  local pattern="$3"
  local body
  body="$(section_body "$file" "$section")" || return 1
  printf '%s\n' "$body" | grep -E -- "$pattern" >/dev/null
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

# Only the named method counts. A sibling in the same impl that still has the
# old call must not make a rewritten db_open_options look correct.
method_contains() {
  local file="$1"
  local impl="$2"
  local method="$3"
  local needle="$4"
  local impl_text method_text
  impl_text="$(impl_body "$file" "$impl")"
  [[ -n "$impl_text" ]] || return 1
  method_text="$(printf '%s\n' "$impl_text" | awk -v method="$method" '
    function stripped(line,    text) {
      text = line
      gsub(/"[^"\\]*(\\.[^"\\]*)*"/, "", text)
      return text
    }
    function delta(line,    text, i, c, n) {
      text = stripped(line)
      n = 0
      for (i = 1; i <= length(text); i++) {
        c = substr(text, i, 1)
        if (c == "{") n++
        else if (c == "}") n--
      }
      return n
    }
    function opens(line,    text) {
      text = stripped(line)
      return gsub(/\{/, "{", text)
    }
    $0 ~ "^[[:space:]]*(pub(\\([^)]*\\))?[[:space:]]+)?fn " method "\\(" { grab = 1 }
    grab {
      print
      depth += delta($0)
      if (opens($0) > 0) opened = 1
      if (opened && depth <= 0) exit
    }
  ')"
  [[ "$method_text" == *"$needle"* ]]
}

final_stage() {
  awk '
    /^FROM / { stage = ""; has = 1 }
    has { stage = stage $0 ORS }
    END { printf "%s", stage }
  ' "$1"
}

# The last assignment in the runtime stage is the one the container keeps.
final_stage_sets_remote_db() {
  local stage last
  stage="$(final_stage "$1")"
  last="$(printf '%s\n' "$stage" | awk '
    $0 ~ /^ENV JMODGUARD_REQUIRE_REMOTE_DB=/ { value = $0 }
    END { print value }
  ')"
  [[ "$last" == "ENV JMODGUARD_REQUIRE_REMOTE_DB=1" ]]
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
  {
    echo '[dependencies]'
    echo 'serenity = "1"'
    i=0
    while [ "$i" -lt 20000 ]; do
      echo "crate${i} = \"1\""
      i=$((i + 1))
    done
    echo '[dev-dependencies]'
  } >"$tmp"
  section_matches "$tmp" "[dependencies]" '^serenity[[:space:]]*=' \
    || fail "self-test: a large section hid a real dependency match"

  impl_file="$(mktemp)"
  cat >"$impl_file" <<'EOF'
impl BotProcessConfig {
    pub fn note(&self) {
        self.db.open_options(&self.bot, true)
    }
    pub fn db_open_options(&self) -> DbOpenOptions {
        self.db.open_options(&self.bot, false)
    }
}
impl ApiProcessConfig {
    pub fn note(&self) {
        self.db.open_options(&self.bot, false)
    }
    pub fn db_open_options(&self) -> DbOpenOptions {
        self.db.open_options(&self.bot, true)
    }
}
EOF
  if method_contains "$impl_file" BotProcessConfig db_open_options 'open_options(&self.bot, true)'; then
    fail "self-test: a sibling method satisfied the bot migrate check"
  fi
  method_contains "$impl_file" BotProcessConfig db_open_options 'open_options(&self.bot, false)' \
    || fail "self-test: missed the bot db_open_options flag"
  if method_contains "$impl_file" ApiProcessConfig db_open_options 'open_options(&self.bot, false)'; then
    fail "self-test: a sibling method satisfied the API migrate check"
  fi
  method_contains "$impl_file" ApiProcessConfig db_open_options 'open_options(&self.bot, true)' \
    || fail "self-test: missed the API db_open_options flag"
  cat >"$impl_file" <<'EOF'
impl BotProcessConfig {
    pub fn db_open_options(&self) -> DbOpenOptions {
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!("opening {db}");
        }
        self.db.open_options(&self.bot, true)
    }
}
EOF
  method_contains "$impl_file" BotProcessConfig db_open_options 'open_options(&self.bot, true)' \
    || fail "self-test: a nested block hid the migrate call"

  cat >"$impl_file" <<'EOF'
FROM rust:1.100.0-trixie@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa AS builder
ENV JMODGUARD_REQUIRE_REMOTE_DB=1
FROM debian:trixie-slim
ENV OTHER=1
EOF
  if final_stage_sets_remote_db "$impl_file"; then
    fail "self-test: builder-only remote DB setting counted for the runtime stage"
  fi
  cat >"$impl_file" <<'EOF'
FROM rust:1.100.0-trixie AS builder
ENV JMODGUARD_REQUIRE_REMOTE_DB=1
FROM debian:trixie-slim
ENV JMODGUARD_REQUIRE_REMOTE_DB=0
ENV JMODGUARD_REQUIRE_REMOTE_DB=1
EOF
  final_stage_sets_remote_db "$impl_file" \
    || fail "self-test: the last runtime assignment must win"
  rm -f "$tmp" "$impl_file"
}

check_tree() {
  local channel channel_re msrv versions version dockerfile tag
  channel="$(awk -F'"' '/^channel = / { print $2; exit }' "$root/rust-toolchain.toml")"
  [[ "$channel" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "rust-toolchain channel must be X.Y.Z, found: ${channel:-empty}"
  msrv="${channel%.*}"

  versions="$(grep -E '^rust-version = "' "$root/Cargo.toml" || true)"
  [[ -n "$versions" ]] || fail "Cargo.toml has no rust-version pin"
  while IFS= read -r line; do
    version="$(printf '%s\n' "$line" | sed -E 's/.*"([^"]+)".*/\1/')"
    [[ "$version" == "$msrv" ]] || fail "Cargo.toml rust-version ${version} must be ${msrv} (from channel ${channel})"
  done <<<"$versions"

  local bot_from api_from
  bot_from="$(awk '/^FROM rust:/ { print; exit }' "$root/Dockerfile.bot")"
  api_from="$(awk '/^FROM rust:/ { print; exit }' "$root/Dockerfile.api")"
  [[ "$bot_from" == "FROM rust:${channel}-"*@sha256:* ]] \
    || fail "Dockerfile.bot builder must pin rust:${channel} by digest, found: ${bot_from:-missing}"
  channel_re="${channel//./\\.}"
  [[ "$bot_from" =~ ^FROM\ rust:${channel_re}-[^@[:space:]]+@sha256:[0-9a-f]{64}([[:space:]]+AS[[:space:]].+)?$ ]] \
    || fail "Dockerfile.bot builder digest is not a full sha256 pin: $bot_from"
  [[ "$api_from" == "$bot_from" ]] \
    || fail "Dockerfile.api builder must use the same pinned image as Dockerfile.bot"
  for dockerfile in Dockerfile.bot Dockerfile.api; do
    final_stage_sets_remote_db "$root/$dockerfile" \
      || fail "$dockerfile runtime stage must set JMODGUARD_REQUIRE_REMOTE_DB=1"
  done

  method_contains "$root/src/config.rs" BotProcessConfig db_open_options 'open_options(&self.bot, true)' \
    || fail "BotProcessConfig::db_open_options must migrate (open_options true)"
  if method_contains "$root/src/config.rs" BotProcessConfig db_open_options 'open_options(&self.bot, false)'; then
    fail "BotProcessConfig::db_open_options must not pass migrate false"
  fi
  method_contains "$root/src/config.rs" ApiProcessConfig db_open_options 'open_options(&self.bot, false)' \
    || fail "ApiProcessConfig::db_open_options must not migrate (open_options false)"
  if method_contains "$root/src/config.rs" ApiProcessConfig db_open_options 'open_options(&self.bot, true)'; then
    fail "ApiProcessConfig::db_open_options must not pass migrate true"
  fi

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

  tag="$(awk -F'"' '/^tag = / { print $2; exit }' "$root/dylint.toml")"
  [[ "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] \
    || fail "dylint.toml must pin a vX.Y.Z library tag, found: ${tag:-empty}"
}

self_test
check_tree
echo "check-pinned-facts: ok"
