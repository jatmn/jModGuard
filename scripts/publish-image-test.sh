#!/usr/bin/env bash
# Offline publication contract tests; never log in, push, or contact GitHub Actions.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

fail() {
  echo "publish-image-test: $*" >&2
  exit 1
}

ensure_cosign() {
  if command -v cosign >/dev/null; then
    return 0
  fi
  local version='v2.6.5'
  local cache="${TMPDIR:-/tmp}/jmodguard-cosign-${version}"
  mkdir -p "$cache"
  if [[ ! -x "$cache/cosign" ]]; then
    local url="https://github.com/sigstore/cosign/releases/download/${version}/cosign-linux-amd64"
    curl -fsSL "$url" -o "$cache/cosign" || fail "could not download cosign ${version}"
    chmod 700 "$cache/cosign"
  fi
  PATH="$cache:$PATH"
  export PATH
  command -v cosign >/dev/null || fail 'cosign is required for publish-image-test.sh'
}
ensure_cosign
TEST_SIGNING_DIR="$(mktemp -d "${TMPDIR:-/tmp}/publish-image-signing-XXXXXX")"
TEST_SIGNING_PASSWORD="$(head -c 32 /dev/urandom | base64 | tr -d '\n/=')"
cleanup_test_signing() {
  rm -rf "$TEST_SIGNING_DIR"
}
TEST_SIGNING_TRAP="$(trap -p EXIT || true)"
trap 'cleanup_test_signing' EXIT
# shellcheck disable=SC2218 # invokes real cosign binary before later test mock
COSIGN_PASSWORD="$TEST_SIGNING_PASSWORD" command cosign generate-key-pair \
  --output-key-prefix "$TEST_SIGNING_DIR/update-signing"
SIGNING_KEY_VALUE="$(<"$TEST_SIGNING_DIR/update-signing.key")"
SIGNING_PASSWORD_VALUE="$TEST_SIGNING_PASSWORD"
TEST_SIGNING_PUBLIC_KEY="$TEST_SIGNING_DIR/update-signing.pub"
MOCK_BUILD_DIGEST="sha256:$(printf '0%.0s' {1..64})"

staging_ref() {
  publish_staging_ref "ghcr.io/jatmn/jmodguard-${1}" "${2:-$HEAD_SHA}"
}

assert_signing_secrets_not_in_environ() {
  signing_secrets_in_environ && fail 'signing secrets must not remain in the process environment'
  local line
  while IFS= read -r line; do
    [[ "$line" == JMODGUARD_UPDATE_SIGNING_KEY=* || "$line" == JMODGUARD_UPDATE_SIGNING_PASSWORD=* ]] \
      && fail "signing secret leaked in environ: ${line%%=*}"
  done <"/proc/self/environ"
}

# shellcheck disable=SC1091
JMODGUARD_PUBLISH_IMAGE_LIB=1 source "$root/scripts/publish-image.sh"
SIGNING_PUBLIC_KEY="$TEST_SIGNING_PUBLIC_KEY"
export SIGNING_PUBLIC_KEY

HEAD_SHA="$(printf 'a%.0s' {1..40})"
BASE_SHA="$(printf 'b%.0s' {1..40})"

with_main() {
  GITHUB_ACTIONS=true
  GITHUB_REPOSITORY=jatmn/jModGuard
  GITHUB_EVENT_NAME=push
  GITHUB_REF=refs/heads/main
  GITHUB_SHA="$HEAD_SHA"
  GITHUB_RUN_ATTEMPT=1
  GITHUB_ACTOR=jatmn
  GITHUB_TRIGGERING_ACTOR=jatmn
  GITHUB_ACTOR_ID=12479882
  JMODGUARD_PUBLISH_SOURCE=""
  JMODGUARD_RELEASE_TAG=""
  JMODGUARD_RELEASE_SHA=""
  export GITHUB_ACTIONS GITHUB_REPOSITORY GITHUB_EVENT_NAME GITHUB_REF GITHUB_SHA \
    GITHUB_RUN_ATTEMPT GITHUB_ACTOR GITHUB_TRIGGERING_ACTOR GITHUB_ACTOR_ID JMODGUARD_PUBLISH_SOURCE \
    JMODGUARD_RELEASE_TAG JMODGUARD_RELEASE_SHA
}

assert_eq() {
  [[ "$1" == "$2" ]] || fail "expected '$2', got '$1'"
}

assert_request() {
  local got
  got="$(publish_request)"
  assert_eq "$got" "$1"
}

# Stable releases retain the root package and version manifest contract.
node --input-type=commonjs - <<'JS'
const assert = require("node:assert/strict");
const fs = require("node:fs");
const config = JSON.parse(fs.readFileSync("release-please-config.json", "utf8"));
const manifest = JSON.parse(fs.readFileSync(".release-please-manifest.json", "utf8"));
assert.equal(config["release-type"], "simple");
assert.equal(config["include-v-in-tag"], true);
assert.equal(config["bump-minor-pre-major"], true);
assert.equal(config["bump-patch-for-minor-pre-major"], true);
assert.deepEqual(Object.keys(config.packages), ["."]);
assert.deepEqual(Object.keys(manifest), ["."]);
assert.match(manifest["."], /^[0-9]+\.[0-9]+\.[0-9]+$/);
// Release PRs must bump the workspace packages in Cargo.lock, or --locked CI fails.
// Release Please runs every updater for a path (slashes trimmed here, globs
// expanded), so allow exactly one Cargo.lock updater and no globs.
// String entries use the generic updater on that path.
const extraFiles = config.packages["."]["extra-files"];
assert.ok(extraFiles.every((f) => !f.glob));
const lockFiles = extraFiles.filter(
  (f) => (typeof f === "string" ? f : f.path).replace(/^\/+|\/+$/g, "") === "Cargo.lock",
);
assert.equal(lockFiles.length, 1);
const [lockFile] = lockFiles;
assert.equal(lockFile.type, "toml");
const names = [...lockFile.jsonpath.matchAll(/@\.name\.value === '([^']+)'/g)].map((m) => m[1]);
assert.equal(
  lockFile.jsonpath,
  `$.package[?(${[...names].sort().map((n) => `@.name.value === '${n}'`).join(" || ")})].version`,
);
assert.ok(names.includes("jmodguard"));
// The selector matches by name: each name must be one local entry at the release version.
const lockEntries = fs.readFileSync("Cargo.lock", "utf8").split("\n[[package]]\n").slice(1)
  .map((entry) => ({
    name: entry.match(/^name = "([^"]+)"$/m)[1],
    version: entry.match(/^version = "([^"]+)"$/m)[1],
    local: !/^source = /m.test(entry),
  }));
for (const name of names) {
  assert.deepEqual(
    lockEntries.filter((p) => p.name === name),
    [{ name, version: manifest["."], local: true }],
  );
}
JS

with_main
assert_request $'main\t'
JMODGUARD_RELEASE_TAG=v1.2.3 JMODGUARD_RELEASE_SHA="$BASE_SHA" assert_request $'release\trefs/tags/v1.2.3'
GITHUB_REF=refs/tags/v1 assert_request $'tag\trefs/tags/v1'
for identity in GITHUB_ACTOR=outsider GITHUB_TRIGGERING_ACTOR=outsider GITHUB_ACTOR_ID=123; do
  field="${identity%%=*}"
  if rejection="$(export "$field=${identity#*=}"; GITHUB_REF=refs/tags/v1 publish_request 2>&1)"; then
    fail "tag push with $field set to a non-owner must fail"
  fi
  [[ "$rejection" == *'Tag publication requires the repository owner' ]] \
    || fail "tag push with $field set to a non-owner failed for the wrong reason: $rejection"
done
for event in pull_request pull_request_target merge_group release issue_comment; do
  GITHUB_EVENT_NAME="$event" assert_request skip
done
GITHUB_REPOSITORY=outsider/jModGuard assert_request skip
GITHUB_REF=refs/heads/feature assert_request skip
GITHUB_EVENT_NAME=schedule assert_request $'nightly\t'
GITHUB_EVENT_NAME=workflow_dispatch assert_request skip
unset GITHUB_ACTIONS
if (publish_request) >/dev/null 2>&1; then fail 'non-Actions publication must fail'; fi
with_main
GITHUB_EVENT_NAME=workflow_dispatch
JMODGUARD_PUBLISH_SOURCE="$HEAD_SHA" assert_request $'manual\t'"$HEAD_SHA"
JMODGUARD_PUBLISH_SOURCE='refs/tags/release/v1+meta' assert_request $'manual\trefs/tags/release/v1+meta'
for ref in main HEAD abc123 refs/heads/main v1 -oops; do
  if (JMODGUARD_PUBLISH_SOURCE="$ref" publish_request) >/dev/null 2>&1; then fail "manual source $ref must fail"; fi
done
JMODGUARD_PUBLISH_SOURCE="$HEAD_SHA"
for actor in GITHUB_ACTOR GITHUB_TRIGGERING_ACTOR GITHUB_ACTOR_ID; do
  if (export "$actor=outsider"; publish_request) >/dev/null 2>&1; then fail "$actor must be owner-only"; fi
done
if (GITHUB_REF=refs/heads/feature publish_request) >/dev/null 2>&1; then fail 'manual publication must use main'; fi
with_main

# Preserve the publisher's argv-only execution contract.
grep -Eq 'eval |bash -c|python3|shell=True' "$root/scripts/publish-image.sh" \
  && fail 'publisher must not eval, invoke python, or use bash -c'
grep -Fq 'run_git() { git "$@" || publish_fail "git failed: $*"; }' "$root/scripts/publish-image.sh" \
  || fail 'publisher must invoke git as an argv list'
grep -Fq 'docker "$@" || publish_fail "docker failed: $*"' "$root/scripts/publish-image.sh" \
  || fail 'publisher must invoke docker as an argv list'

# Build once without pushing, then retry only the push with the same build
# arguments and fresh metadata, whatever the registry's error text says.
# Docker and the backoff clock are local stand-ins.
(
  push_trace="$TEST_SIGNING_DIR/push-trace"
  push_metadata="$TEST_SIGNING_DIR/build-metadata"
  build_context="$TEST_SIGNING_DIR/source context"
  # shellcheck disable=SC2034 # referenced by nameref in argv_matches
  build=(buildx build --cache-from "type=registry,ref=ghcr.io/jatmn/jmodguard-api:buildcache" --tag "$(staging_ref api)" "$build_context")
  push=(buildx build --push --cache-from "type=registry,ref=ghcr.io/jatmn/jmodguard-api:buildcache" --cache-to "type=registry,ref=ghcr.io/jatmn/jmodguard-api:buildcache,mode=max,image-manifest=true,oci-mediatypes=true,ignore-error=true" --tag "$(staging_ref api)" "$build_context" --metadata-file "$push_metadata")
  push_error='ERROR: failed to push: blob unknown to registry'
  argv_matches() {
    local -n expected_argv="$1"
    local expected_arg
    shift
    [[ $# -eq ${#expected_argv[@]} ]] || return 1
    for expected_arg in "${expected_argv[@]}"; do
      [[ "$1" == "$expected_arg" ]] || return 1
      shift
    done
  }
  docker() {
    local attempt
    if argv_matches build "$@"; then
      printf 'build\n' >>"$push_trace"
      if (( build_fails )); then
        printf 'ERROR: failed to build: compiler exited with error\n' >&2
        return 1
      fi
      return 0
    fi
    argv_matches push "$@" || fail "unexpected Docker arguments: $(printf '%q ' "$@")"
    [[ ! -s "$push_metadata" ]] || fail 'build metadata must be empty at the start of each attempt'
    printf 'push\n' >>"$push_trace"
    attempt="$(grep -c '^push$' "$push_trace")"
    if (( attempt <= push_failures )); then
      printf 'partial\n' >"$push_metadata"
      printf '%s\n' "$push_error" >&2
      return 1
    fi
    printf 'complete\n' >"$push_metadata"
  }
  sleep() { printf 'sleep %s\n' "$1" >>"$push_trace"; }

  build_fails=0
  expected_traces=($'build\npush' $'build\npush\nsleep 5\npush' $'build\npush\nsleep 5\npush\nsleep 10\npush')
  for push_failures in 0 1 2 3 4; do
    : >"$push_trace"
    status=0
    (run_docker "${push[@]}") 2>"$TEST_SIGNING_DIR/push-output" || status=$?
    if (( push_failures < 3 )); then
      assert_eq "$status" 0
      assert_eq "$(<"$push_metadata")" complete
    else
      [[ "$status" != 0 ]] || fail 'persistent registry errors must fail'
    fi
    expected_index=$((push_failures < 2 ? push_failures : 2))
    assert_eq "$(<"$push_trace")" "${expected_traces[expected_index]}"
    if (( push_failures > 0 )); then
      grep -Fxq "$push_error" "$TEST_SIGNING_DIR/push-output" || fail 'failed attempt must retain its registry diagnostic'
    fi
  done

  build_fails=1
  push_failures=0
  : >"$push_trace"
  if (run_docker "${push[@]}") >/dev/null 2>&1; then fail 'build errors must fail'; fi
  assert_eq "$(<"$push_trace")" build
)

# Real file-backed plan survives retries without resolving a moved tag again.
plan_scratch="$(mktemp -d)"
JMODGUARD_PUBLICATION_PLAN_FILE="$plan_scratch/plan.json"
export JMODGUARD_PUBLICATION_PLAN_FILE
run_git() {
  case "$1 $2" in
    'rev-parse HEAD') printf '%s\n' "$HEAD_SHA" ;;
    'status --porcelain') printf '' ;;
    *) fail "unexpected git $*" ;;
  esac
}
resolve_source() { printf '%s\t%s\n' "$BASE_SHA" v1; }
GITHUB_EVENT_NAME=workflow_dispatch JMODGUARD_PUBLISH_SOURCE=refs/tags/v1 prepare
JMODGUARD_PUBLISH_SOURCE=refs/tags/v1 GITHUB_EVENT_NAME=workflow_dispatch read_plan manual refs/tags/v1 "$HEAD_SHA" >"$plan_scratch/resolved"
assert_eq "$(cat "$plan_scratch/resolved")" "$(printf '%s\t%s' "$BASE_SHA" v1)"
resolve_source() { fail 'retry must not resolve the source again'; }
GITHUB_EVENT_NAME=workflow_dispatch JMODGUARD_PUBLISH_SOURCE=refs/tags/v1 prepare
rm -rf "$plan_scratch"
unset JMODGUARD_PUBLICATION_PLAN_FILE

JMODGUARD_PUBLISH_IMAGE_LIB=1 source "$root/scripts/publish-image.sh"
# Untrusted events must stop before reading plans, obtaining credentials or using Git/Docker.
run_git() { fail "unexpected git $*"; }
run_docker() { fail "unexpected docker $*"; }
read_publication_plan() { fail 'untrusted event read publication plan'; }
GITHUB_EVENT_NAME=pull_request prepare
( GITHUB_EVENT_NAME=pull_request publish_component bot ) >/dev/null 2>&1 || true
with_main
JMODGUARD_PUBLISH_IMAGE_LIB=1 source "$root/scripts/publish-image.sh"
run_git() {
  case "$1" in
    rev-parse) printf '%s\n' "$HEAD_SHA" ;;
    status) printf ' M src/lib.rs\n' ;;
    *) fail "unexpected git $*" ;;
  esac
}
if (publish_component bot) >/dev/null 2>&1; then fail 'dirty checkout must fail'; fi
# Verify the actual runner masking protocol, including control characters.
assert_eq "$(redact_tokens 'a%b' $'c\nd')" $'::add-mask::a%25b\n::add-mask::c%0Ad'

contains_arg() {
  local needle="$1"
  shift
  local arg
  for arg in "$@"; do
    [[ "$arg" == "$needle" ]] && return 0
  done
  return 1
}

# grep the elements of the array named by $1, one per line. Capture the text
# first: piping a multi-argument printf into grep -q can kill printf with
# SIGPIPE when grep exits at an early match, and pipefail then reports 141.
grep_array() {
  local -n grep_array_items="$1"
  local text
  shift
  text="$(printf '%s\n' "${grep_array_items[@]}")"
  grep "$@" <<<"$text"
}
# More than a pipe buffer of lines with the match first: a pipe into grep -q
# would end in SIGPIPE here.
grep_array_probe=(match)
for ((i = 0; i < 20000; i++)); do grep_array_probe+=("filler line $i"); done
grep_array grep_array_probe -qx match || fail 'grep_array must match an early line in a large array'
unset grep_array_probe

readarray -d '' -t nightly_args < <(build_args bot "$HEAD_SHA" "nightly-20260915-${HEAD_SHA:0:12}" . nightly current "$(staging_ref bot)")
contains_arg "ghcr.io/jatmn/jmodguard-bot:latest" "${nightly_args[@]}" \
  && fail 'nightly must not move latest'
contains_arg "$(staging_ref bot)" "${nightly_args[@]}" \
  || fail 'nightly must tag the staging reference'
contains_arg "ghcr.io/jatmn/jmodguard-bot:nightly-20260915-${HEAD_SHA:0:12}" "${nightly_args[@]}" \
  && fail 'nightly must not push the unique label before verification and signing'
contains_arg "ghcr.io/jatmn/jmodguard-bot:nightly" "${nightly_args[@]}" \
  && fail 'Nightly pointer must move only after verification'

readarray -d '' -t stable_args < <(build_args bot "$HEAD_SHA" v1.2.3 . stable current "$(staging_ref bot)")
contains_arg "ghcr.io/jatmn/jmodguard-bot:latest" "${stable_args[@]}" \
  && fail 'stable must not move latest before verification'
contains_arg "ghcr.io/jatmn/jmodguard-bot:v1.2.3" "${stable_args[@]}" \
  && fail 'stable must not push the version tag before verification and signing'
contains_arg "ghcr.io/jatmn/jmodguard-bot:stable" "${stable_args[@]}" \
  && fail 'Stable pointer must move only after verification'

# Tag promotion happens after the build. Check the full set for each source.
for mode in main tag manual nightly; do
  case "$mode" in
    main|manual)
      label=""
      expected_tags="$(printf '%s\n' "$HEAD_SHA" latest)" ;;
    tag)
      label=v1.2.3
      expected_tags="$(printf '%s\n' "$HEAD_SHA" "$label" latest stable)" ;;
    nightly)
      label="nightly-20260915-${HEAD_SHA:0:12}"
      expected_tags="$(printf '%s\n' "$HEAD_SHA" "$label" nightly)" ;;
  esac
  channel="$(channel_for "$mode" "$label" || true)"
  actual_tags="$(promotion_tag_list "$HEAD_SHA" "$label" "$channel")"
  [[ "$actual_tags" == "$expected_tags" ]] \
    || fail "$mode promotion tags: expected [$expected_tags], got [$actual_tags]"
done

# Every component must describe the core schema in the selected build source.
# Exact runtime ranges keep the bot and API paired when the schema advances.
for component in bot api webui; do
  readarray -d '' -t schema_args < <(build_args "$component" "$HEAD_SHA" "" . "" current "$(staging_ref "$component")")
  for field in min-schema max-schema result-schema; do
    contains_arg "io.jmodguard.${field}=39" "${schema_args[@]}" \
      || fail "${component} must advertise current schema 39 (${field})"
  done
done

# Service builds cache intermediate builder stages through a dedicated :buildcache
# registry tag only for confirmed public-repository non-manual builds; private trials,
# unset visibility, manual historical builds, legacy layouts and WebUI never overwrite it.
assert_only_inline_cache_to() {
  local label="$1"
  shift
  local found_inline=0 i=0 next=""
  local -a argv=("$@")
  while (( i < ${#argv[@]} )); do
    case "${argv[$i]}" in
      --cache-to)
        next="${argv[$((i + 1))]:-}"
        if [[ "$next" == "type=inline" ]]; then
          found_inline=1
        else
          fail "${label} must not export non-inline cache (${next})"
        fi
        (( i += 2 ))
        continue
        ;;
      --cache-to=*)
        next="${argv[$i]#--cache-to=}"
        if [[ "$next" == "type=inline" ]]; then
          found_inline=1
        else
          fail "${label} must not export non-inline cache (${next})"
        fi
        ;;
    esac
    (( i += 1 ))
  done
  (( found_inline == 1 )) || fail "${label} must use inline cache export"
}
for component in bot api; do
  image="ghcr.io/jatmn/jmodguard-${component}"
  for cache_mode in main release nightly; do
    readarray -d '' -t cache_args < <(JMODGUARD_REPOSITORY_PRIVATE=false build_args "$component" "$HEAD_SHA" "" . "" current "$(staging_ref "$component")" "$cache_mode")
    contains_arg "type=registry,ref=${image}:buildcache" "${cache_args[@]}" \
      || fail "${component} (${cache_mode}) must import :buildcache"
    contains_arg "type=registry,ref=${image}:latest" "${cache_args[@]}" \
      || fail "${component} (${cache_mode}) must keep :latest cache fallback"
    contains_arg "type=registry,ref=${image}:buildcache,mode=max,image-manifest=true,oci-mediatypes=true,ignore-error=true" "${cache_args[@]}" \
      || fail "${component} (${cache_mode}) must export mode=max :buildcache"
  done
  readarray -d '' -t private_cache_args < <(JMODGUARD_REPOSITORY_PRIVATE=true build_args "$component" "$HEAD_SHA" "" . "" current "$(staging_ref "$component")" main)
  assert_only_inline_cache_to "${component} private build" "${private_cache_args[@]}"
  readarray -d '' -t unset_vis_cache_args < <(env -u JMODGUARD_REPOSITORY_PRIVATE bash -c 'JMODGUARD_PUBLISH_IMAGE_LIB=1 source "$1"; build_args "$2" "$3" "" . "" current "$4" main' _ "$root/scripts/publish-image.sh" "$component" "$HEAD_SHA" "$(staging_ref "$component")")
  assert_only_inline_cache_to "${component} build with unset visibility" "${unset_vis_cache_args[@]}"
  readarray -d '' -t manual_cache_args < <(JMODGUARD_REPOSITORY_PRIVATE=false build_args "$component" "$HEAD_SHA" "" . "" current "$(staging_ref "$component")" manual)
  contains_arg "type=registry,ref=${image}:buildcache" "${manual_cache_args[@]}" \
    || fail "${component} manual build may still import :buildcache"
  assert_only_inline_cache_to "${component} manual build" "${manual_cache_args[@]}"
  readarray -d '' -t legacy_cache_args < <(JMODGUARD_REPOSITORY_PRIVATE=false build_args "$component" "$HEAD_SHA" "" . "" legacy "$(staging_ref "$component")" main)
  assert_only_inline_cache_to "${component} legacy build" "${legacy_cache_args[@]}"
  grep_array legacy_cache_args -q ':buildcache' \
    && fail "${component} legacy build must not touch :buildcache"
done
readarray -d '' -t webui_cache_args < <(build_args webui "$HEAD_SHA" "" . "" current "$(staging_ref webui)" main)
contains_arg "type=registry,ref=ghcr.io/jatmn/jmodguard-webui:latest" "${webui_cache_args[@]}" \
  || fail 'webui must import :latest cache'
contains_arg "type=inline" "${webui_cache_args[@]}" \
  || fail 'webui must keep inline cache export'
grep_array webui_cache_args -q ':buildcache' \
  && fail 'webui must not use :buildcache'

# Migration origins are distinct from exact application runtime ranges.
for field in update-control=3 upgrade-min-core=23 upgrade-min-guild=17 guild-schema=26; do
  contains_arg "io.jmodguard.${field}" "${schema_args[@]}" || fail "missing coordinated metadata ${field}"
done

# Capability labels come from the selected source, independently of SHA.
readarray -d '' -t launcher_args < <(build_args bot "$HEAD_SHA" "" . "" current "$(staging_ref bot)")
for field in launcher-revision=51 min-launcher-revision=7 base-abi=debian-trixie-amd64; do
  contains_arg "io.jmodguard.${field}" "${launcher_args[@]}" || fail "missing launcher requirement ${field}"
done
launcher_source="$(mktemp -d)"
mkdir -p "$launcher_source/src/db" "$launcher_source/migrations/guild"
cp src/db.rs "$launcher_source/src/db.rs"
cp migrations/guild/current_version.txt "$launcher_source/migrations/guild/current_version.txt"
sed -e 's/^pub const LAUNCHER_REVISION: u32 = 51;$/pub const LAUNCHER_REVISION: u32 = 52;/' \
    src/db/update_control.rs >"$launcher_source/src/db/update_control.rs"
readarray -d '' -t launcher_args < <(build_args api "$HEAD_SHA" "" "$launcher_source" "" current "$(staging_ref api)")
# A selected service source without a declared runtime predates Trixie.
for field in launcher-revision=52 min-launcher-revision=7 base-abi=debian-bookworm-amd64; do
  contains_arg "io.jmodguard.${field}" "${launcher_args[@]}" || fail "selected source lost ${field}"
done

# Historical coordinated sources keep the Rust-expression filename. Metadata
# must come from that source, even when the publisher uses the text filename.
write_historical_core_source() {
  local target=$1 version=$2 number
  {
    printf 'const MIGRATIONS: &[&str] = &[\n'
    for ((number = 1; number <= version; number++)); do
      printf '    include_str!("../migrations/%04d_fixture.sql"),\n' "$number"
    done
    printf '];\n'
  } > "$target"
}

write_historical_core_source "$launcher_source/src/db.rs" 23
mv "$launcher_source/migrations/guild/current_version.txt" "$launcher_source/migrations/guild/current_version.rs"
printf '16\n' >"$launcher_source/migrations/guild/current_version.rs"
for component in bot api webui; do
  readarray -d '' -t historical_args < <(build_args "$component" "$BASE_SHA" "" "$launcher_source" "" current "$(staging_ref "$component" "$BASE_SHA")")
  for field in guild-schema=16 upgrade-min-core=15 upgrade-min-guild=1; do
    contains_arg "io.jmodguard.${field}" "${historical_args[@]}" \
      || fail "${component} must advertise the historical source's ${field}"
  done
done
printf 'invalid\n' >"$launcher_source/migrations/guild/current_version.txt"
if (build_args bot "$HEAD_SHA" "" "$launcher_source" "" current "$(staging_ref bot)") >/dev/null 2>&1; then
  fail 'invalid current guild schema must fail even when a historical file exists'
fi
rm "$launcher_source/migrations/guild/current_version.txt"
printf 'invalid\n' >"$launcher_source/migrations/guild/current_version.rs"
if (build_args bot "$BASE_SHA" "" "$launcher_source" "" current "$(staging_ref bot "$BASE_SHA")") >/dev/null 2>&1; then
  fail 'invalid historical guild schema must fail'
fi
rm "$launcher_source/migrations/guild/current_version.rs"
if (build_args bot "$BASE_SHA" "" "$launcher_source" "" current "$(staging_ref bot "$BASE_SHA")") >/dev/null 2>&1; then
  fail 'missing selected guild schema must fail'
fi
rm -rf "$launcher_source"

# Publishing an older source must keep its schema, not the publisher's schema.
schema_source="$(mktemp -d)"
mkdir -p "$schema_source/src"
write_historical_core_source "$schema_source/src/db.rs" 15
readarray -d '' -t old_schema_args < <(build_args bot "$BASE_SHA" "" "$schema_source" "" current "$(staging_ref bot "$BASE_SHA")")
contains_arg "io.jmodguard.update-control=2" "${old_schema_args[@]}" && fail 'historical sources cannot claim coordinated-update support'

for field in min-schema max-schema result-schema; do
  contains_arg "io.jmodguard.${field}=15" "${old_schema_args[@]}" \
    || fail "historical source must retain schema15 (${field})"
done
# The pre-fix schema16 source had literal schema15 launcher observations.
# Republishing it may produce a dashboard image, never an eligible launcher.
write_historical_core_source "$schema_source/src/db.rs" 16
mkdir -p "$schema_source/crates/updater/src"
printf 'min_schema: 15,\nmax_schema: 15,\n' >"$schema_source/crates/updater/src/main.rs"
for component in bot api; do
  readarray -d '' -t broken_launcher_args < <(build_args "$component" "$BASE_SHA" "" "$schema_source" "" current "$(staging_ref "$component" "$BASE_SHA")")
  contains_arg "io.jmodguard.result-schema=16" "${broken_launcher_args[@]}" \
    || fail 'historical schema16 labels must remain truthful'
  contains_arg "io.jmodguard.launcher-protocol=1" "${broken_launcher_args[@]}" \
    && fail 'historical schema15-reporting launcher must not be installable on schema16'
done
printf 'invalid source\n' >"$schema_source/src/db.rs"
if (build_args bot "$HEAD_SHA" "" "$schema_source" "" current "$(staging_ref bot)") >/dev/null 2>&1; then
  fail 'unknown schema must not produce installable image labels'
fi
rm -rf "$schema_source"

reload_publisher() {
  # shellcheck disable=SC1091
  JMODGUARD_PUBLISH_IMAGE_LIB=1 source "$root/scripts/publish-image.sh"
  eval "$(declare -f sign_published_digest | sed '1s/^sign_published_digest/_real_sign_published_digest/')"
  SIGNING_PUBLIC_KEY="$TEST_SIGNING_PUBLIC_KEY"
  export SIGNING_PUBLIC_KEY
}

plan_json() {
  local mode="${1:-main}"
  local ref="${2:-}"
  local commit="${3:-$HEAD_SHA}"
  local sha="${4:-$HEAD_SHA}"
  local tag="${5:-}"
  MODE="$mode" REF="$ref" COMMIT="$commit" SHA="$sha" TAG="$tag" node --input-type=commonjs - <<'JS'
process.stdout.write(JSON.stringify({
  mode: process.env.MODE,
  ref: process.env.REF,
  commit: process.env.COMMIT,
  sha: process.env.SHA,
  tag: process.env.TAG,
}));
JS
}

CALLS=()
LOGIN_INPUT=""
REDACTOR_INPUT=""
BUILD_LINE=""
GITHUB_TOKEN_SEEN=""
FAIL_BUILD=0
FAIL_VERIFY=0
FAIL_RUNTIME=0
FAIL_SIGN=0
PROMOTE_CREATE_ATTEMPTS=0
MOCK_PROMOTE_FAIL_ON=""
SOURCE_LAYOUT=current
TRACE_FILE=""
PUBLISH_TEST_TRACE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/publish-traces-XXXXXX")"

mock_publish_helpers() {
  CALLS=()
  LOGIN_INPUT=""
  REDACTOR_INPUT=""
  BUILD_LINE=""
  GITHUB_TOKEN_SEEN=""
  PROMOTE_CREATE_ATTEMPTS=0
  TRACE_FILE="$(mktemp "${PUBLISH_TEST_TRACE_DIR}/publish-trace-XXXXXX")"

  verify_published_image() {
    printf 'verify %s %s@%s %s\n' "$1" "$2" "$3" "${5:-current}" >>"$TRACE_FILE"
    [[ "$FAIL_VERIFY" == 0 ]] || publish_fail 'effective image verification failed'
    verify_image_runtime_configuration "$1" "${2}@${3}" "${5:-current}" \
      || return 1
  }
  verify_image_runtime_configuration() {
    printf 'verify runtime %s\n' "$1" >>"$TRACE_FILE"
    [[ "$FAIL_RUNTIME" == 0 ]] || return 1
  }
  # The browser bundle itself is tested by package-webui-test.mjs. Here prove
  # publication installs/builds in the selected source worktree before packaging.
  bun() {
    printf 'bun %s\n' "$*" >>"$TRACE_FILE"
    [[ "$2" == --cwd && "$3" == */tools/webui ]] || fail 'Bun must build the selected source'
    if [[ "$1" == run && "$4" == build ]]; then
      signing_secrets_in_environ && fail 'signing secrets must not remain in the process environment during WebUI build'
      [[ -z "$_JMG_SIGNING_KEY_FILE" || ! -f "$_JMG_SIGNING_KEY_FILE" ]] \
        || fail 'signing key file must not exist during WebUI build'
      local context="${3%/tools/webui}"
      mkdir -p "$context/dist"
      cp -R "$root/dist/frontend" "$context/dist/frontend"
    elif [[ "$1" != install || "$4" != --frozen-lockfile || "$5" != --ignore-scripts ]]; then
      fail "unexpected bun invocation: $*"
    fi
  }

  run_git() {
    printf 'git %s\n' "$*" >>"$TRACE_FILE"
    case "$1" in
      rev-parse) printf '%s\n' "$HEAD_SHA" ;;
      status) printf '' ;;
      worktree)
        if [[ "$2" == add ]]; then
          mkdir -p "$4"
          cp "$root/Dockerfile.bot" "$root/Dockerfile.api" "$4/"
          if [[ "$SOURCE_LAYOUT" == current ]]; then
            mkdir -p "$4/scripts" "$4/crates/updater/src" "$4/src"
            cp "$root/src/db.rs" "$4/src/"
            cp "$root/scripts/bootstrap-container.sh" "$root/scripts/package-webui.mjs" "$4/scripts/"
            cp "$root/crates/updater/src/main.rs" "$4/crates/updater/src/"
            cp "$root/Dockerfile.webui" "$4/"
            mkdir -p "$4/tools/webui"
            cp "$root/tools/webui/bun.lock" "$4/tools/webui/"
          elif [[ "$SOURCE_LAYOUT" == legacy ]]; then
            printf 'FROM scratch\nCOPY role /usr/local/bin/jmodguard-bot\n' >"$4/Dockerfile.bot"
            printf 'FROM scratch\nCOPY role /usr/local/bin/jmodguard-api\n' >"$4/Dockerfile.api"
          else
            fail "unknown source layout: $SOURCE_LAYOUT"
          fi
        elif [[ "$2" == remove ]]; then
          rm -rf "$4"
        fi
        ;;
      *) fail "unexpected git $*" ;;
    esac
  }
  run_docker() {
    [[ "$1" != --deadline ]] || shift 2
    printf 'docker %s\n' "$*" >>"$TRACE_FILE"
    if [[ "$1" == login ]]; then
      cat >"${TRACE_FILE}.login"
      mkdir -p "${DOCKER_CONFIG:-/tmp}"
      return 0
    fi
    if [[ "$1" == buildx ]]; then
      if [[ "$2" == build ]]; then
        assert_signing_secrets_not_in_environ
        [[ -z "$_JMG_SIGNING_KEY_FILE" || ! -f "$_JMG_SIGNING_KEY_FILE" ]] \
          || fail 'signing key file must not exist during image build'
        local arg prev=""
        local wrote_metadata=0
        for arg in "$@"; do
          if [[ "$prev" == --metadata-file ]]; then
            printf '{"containerimage.digest":"%s"}\n' "$MOCK_BUILD_DIGEST" >"$arg"
            wrote_metadata=1
          fi
          prev="$arg"
        done
        [[ "$wrote_metadata" == 1 ]] || fail 'image build must record digest metadata'
      fi
      if [[ "$2" == imagetools ]]; then
        if [[ "$*" == *'{{json .Image}}'* ]]; then
          printf '%s' '{"config":{"Labels":{"io.jmodguard.published-at":"2026-10-27T12:00:00Z","org.opencontainers.image.revision":"abc"},"Entrypoint":["/bin/sh","/usr/local/bin/jmodguard-bootstrap"]}}'
          return 0
        fi
        printf '{"digest":"%s","size":10}\n' "$MOCK_BUILD_DIGEST"
        return 0
      fi
      printf '%s\n' "$*" >"${TRACE_FILE}.build"
      printf '%s' "${GITHUB_TOKEN:-}" >"${TRACE_FILE}.gtoken"
      if [[ "$FAIL_BUILD" == 1 ]]; then
        publish_fail 'docker failed: buildx build'
      fi
      return 0
    fi
    return 0
  }
  read_publication_plan() {
    printf 'plan get\n' >>"$TRACE_FILE"
    printf '%s\n' "$PLAN_JSON"
  }
  redact_tokens() {
    printf 'mask tokens\n' >>"$TRACE_FILE"
    GHCR_TOKEN="$1" SOURCE_TOKEN="$2" SIGNING_KEY="${3:-}" SIGNING_PASSWORD="${4:-}" \
      node -e 'process.stdout.write(JSON.stringify({GHCR_TOKEN:process.env.GHCR_TOKEN,GITHUB_TOKEN:process.env.SOURCE_TOKEN,SIGNING_KEY:process.env.SIGNING_KEY,SIGNING_PASSWORD:process.env.SIGNING_PASSWORD}))' >"${TRACE_FILE}.redactor"
  }
  run_cosign() {
    printf 'cosign %s\n' "$*" >>"$TRACE_FILE"
    [[ "$FAIL_SIGN" == 0 ]] || publish_fail 'cosign failed: sign'
  }
  registry_promote_tag() {
    printf 'docker buildx imagetools create %s\n' "$*" >>"$TRACE_FILE"
    if [[ -n "$MOCK_PROMOTE_FAIL_ON" && "$MOCK_PROMOTE_FAIL_ON" == "$((PROMOTE_CREATE_ATTEMPTS + 1))" ]]; then
      PROMOTE_CREATE_ATTEMPTS=$((PROMOTE_CREATE_ATTEMPTS + 1))
      return 1
    fi
    PROMOTE_CREATE_ATTEMPTS=$((PROMOTE_CREATE_ATTEMPTS + 1))
    return 0
  }
  sign_published_digest() {
    printf 'sign %s %s %s\n' "$1" "$2" "$3" >>"$TRACE_FILE"
    SIGNING_PUBLIC_KEY="$TEST_SIGNING_PUBLIC_KEY"
    export SIGNING_PUBLIC_KEY
    _real_sign_published_digest "$1" "$2" "$3"
  }
}

load_trace() {
  CALLS=()
  if [[ -n "$TRACE_FILE" && -f "$TRACE_FILE" ]]; then
    mapfile -t CALLS <"$TRACE_FILE"
  fi
  LOGIN_INPUT=""
  REDACTOR_INPUT=""
  BUILD_LINE=""
  GITHUB_TOKEN_SEEN=""
  [[ -f "${TRACE_FILE}.login" ]] && LOGIN_INPUT="$(cat "${TRACE_FILE}.login")"
  [[ -f "${TRACE_FILE}.redactor" ]] && REDACTOR_INPUT="$(cat "${TRACE_FILE}.redactor")"
  [[ -f "${TRACE_FILE}.build" ]] && BUILD_LINE="$(cat "${TRACE_FILE}.build")"
  [[ -f "${TRACE_FILE}.gtoken" ]] && GITHUB_TOKEN_SEEN="$(cat "${TRACE_FILE}.gtoken")"
  return 0
}

exercise_publish() {
  local changed="$1"
  FAIL_BUILD="${2:-0}"
  FAIL_VERIFY="${7:-0}"
  SOURCE_LAYOUT="${8:-current}"
  local mode="${3:-main}"
  local source_token="${4:-}"
  local plan="${5:-}"
  local component="${6:-api}"
  local ref="" sha="$HEAD_SHA"
  with_main
  GHCR_USERNAME=publisher
  GHCR_TOKEN=test-secret
  GITHUB_TOKEN="$source_token"
  [[ -n "${JMODGUARD_UPDATE_SIGNING_KEY+set}" ]] || JMODGUARD_UPDATE_SIGNING_KEY="$SIGNING_KEY_VALUE"
  [[ -n "${JMODGUARD_UPDATE_SIGNING_PASSWORD+set}" ]] || JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD_VALUE"
  export GHCR_USERNAME GHCR_TOKEN GITHUB_TOKEN
  if [[ "$mode" == manual ]]; then
    ref="${9:-refs/tags/v1}"
    sha="$BASE_SHA"
    GITHUB_EVENT_NAME=workflow_dispatch
    JMODGUARD_PUBLISH_SOURCE="$ref"
    export GITHUB_EVENT_NAME JMODGUARD_PUBLISH_SOURCE
  elif [[ "$mode" == release ]]; then
    ref=refs/tags/v1.2.3
    sha="$BASE_SHA"
    JMODGUARD_RELEASE_TAG=v1.2.3
    JMODGUARD_RELEASE_SHA="$sha"
  fi
  if [[ -n "$plan" ]]; then
    PLAN_JSON="$plan"
  else
    PLAN_JSON="$(plan_json "$mode" "$ref" "$HEAD_SHA" "$sha" "")"
  fi
  export PLAN_JSON
  local scratch saved_tmp
  saved_tmp="${TMPDIR:-/tmp}"
  scratch="$(mktemp -d "${saved_tmp}/publish-exercise-XXXXXX")"
  JMODGUARD_PUBLISH_STATE_DIR="$(mktemp -d "${saved_tmp}/publish-state-XXXXXX")"
  export JMODGUARD_PUBLISH_STATE_DIR
  TMPDIR="$scratch"
  export TMPDIR
  reload_publisher
  mock_publish_helpers
  changed_since_publication() {
    [[ "$changed" == 1 ]]
  }
  resolve_source() {
    [[ "$mode" == manual || "$mode" == release ]] || fail 'only selected-source publication fetches a pinned SHA'
    assert_eq "$1" manual
    assert_eq "$2" "$BASE_SHA"
    assert_eq "$3" "$HEAD_SHA"
    printf '%s\t\n' "$BASE_SHA"
  }
  printf '%s\n' "$TRACE_FILE" >"$PUBLISH_TEST_TRACE_DIR/latest-trace-path"
  local publish_rc=0
  if [[ "$FAIL_BUILD" == 1 || "$FAIL_VERIFY" == 1 ]]; then
    ( publish_component "$component" ) >/dev/null 2>&1 || publish_rc=$?
    TRACE_FILE="$(<"$PUBLISH_TEST_TRACE_DIR/latest-trace-path")"
    load_trace
    [[ "$publish_rc" -ne 0 ]] || fail 'failed build must not succeed'
  else
    local publish_err
    publish_err="$(mktemp "${scratch}/publish-err-XXXXXX")"
    ( publish_component "$component" ) >"$publish_err" 2>&1 || publish_rc=$?
    if [[ "$publish_rc" -ne 0 ]]; then
      PUBLISH_LAST_ERROR="$(<"$publish_err")"
      TRACE_FILE="$(<"$PUBLISH_TEST_TRACE_DIR/latest-trace-path")"
      load_trace
      rm -rf "$scratch"
      TMPDIR="$saved_tmp"
      export TMPDIR
      SOURCE_LAYOUT=current
      return "$publish_rc"
    fi
    rm -f "$publish_err"
  fi
  TRACE_FILE="$(<"$PUBLISH_TEST_TRACE_DIR/latest-trace-path")"
  load_trace
  [[ -z "$(ls -A "$scratch" 2>/dev/null || true)" ]] || fail "scratch leftover: $(ls -A "$scratch")"
  rm -rf "$scratch" "$JMODGUARD_PUBLISH_STATE_DIR"
  TMPDIR="$saved_tmp"
  unset JMODGUARD_PUBLISH_STATE_DIR
  export TMPDIR
  SOURCE_LAYOUT=current
}

reload_publisher
exercise_publish 0
grep_array CALLS -q 'docker buildx build' && fail 'unchanged main must not build'
grep_array CALLS -q 'git worktree' && fail 'unchanged main must not use a worktree'
grep_array CALLS -q 'secret get' && fail 'unchanged main must not read secrets'
grep_array CALLS -q 'docker login' && fail 'unchanged main must not log in'
grep_array CALLS -q 'mask tokens' && fail 'unchanged main must not redact'

with_main
unset GHCR_USERNAME GHCR_TOKEN || true
GITHUB_TOKEN=""
export GITHUB_TOKEN
PLAN_JSON="$(plan_json main "" "$HEAD_SHA" "$HEAD_SHA" "")"
export PLAN_JSON
reload_publisher
mock_publish_helpers
changed_since_publication() { return 1; }
( publish_component api ) >/dev/null 2>&1 || true
load_trace
grep_array CALLS -q 'plan get' \
  || fail 'skip without credentials must still read the plan'
grep_array CALLS -qE 'docker |secret get|mask tokens' \
  && fail "skip without credentials must not touch docker or secrets: ${CALLS[*]}"

exercise_publish 1 || fail "main publication exercise failed: ${PUBLISH_LAST_ERROR:-unknown}"
printf '%s\n' "$BUILD_LINE" | grep -q -- '--provenance=false' || fail 'build must disable provenance'
printf '%s\n' "$BUILD_LINE" | grep -q -- '--sbom=false' || fail 'build must disable sbom'
printf '%s\n' "$BUILD_LINE" | grep -q 'linux/amd64' || fail 'build must be linux/amd64'
printf '%s\n' "$BUILD_LINE" | grep -q -- '--metadata-file' || fail 'build must record output digest metadata'
printf '%s\n' "$BUILD_LINE" | grep -q "$(staging_ref api)" || fail 'build must tag the staging reference'
printf '%s\n' "$BUILD_LINE" | grep -q "ghcr.io/jatmn/jmodguard-api:${HEAD_SHA}" \
  && fail 'build must not push the source-SHA tag before verification and signing'
grep -Fq 'digest_from_build_metadata' "$root/scripts/publish-image.sh" \
  || fail 'publisher must read the build output digest from metadata'
[[ "$BUILD_LINE" != *'--tag ghcr.io/jatmn/jmodguard-api:latest'* ]] \
  || fail 'main build must not move latest before verification'
grep_array CALLS -q 'docker buildx imagetools create --prefer-index=false --tag ghcr.io/jatmn/jmodguard-api:latest' \
  || fail 'verified main image must move latest by digest'
verify_line="$(grep_array CALLS -n '^verify api ' | head -1 | cut -d: -f1)"
sign_line="$(grep_array CALLS -n '^sign api ' | head -1 | cut -d: -f1)"
promote_line="$(grep_array CALLS -n 'docker buildx imagetools create --prefer-index=false --tag ghcr.io/jatmn/jmodguard-api:latest' | head -1 | cut -d: -f1)"
[[ -n "$verify_line" && -n "$sign_line" && -n "$promote_line" && "$verify_line" -lt "$sign_line" && "$sign_line" -lt "$promote_line" ]] \
  || fail 'latest must move only after verification and signing'
[[ "$GITHUB_TOKEN_SEEN" == test-secret ]] || fail "build secret must fall back to GHCR token, got '$GITHUB_TOKEN_SEEN'"
grep_array CALLS -q 'git worktree remove' || fail 'publish must remove the worktree'
grep_array CALLS -q 'test-secret' && fail 'secret must not appear on argv'
[[ "$LOGIN_INPUT" == test-secret ]] || fail 'login must read the token from stdin'
[[ "$(REDACTOR_INPUT="$REDACTOR_INPUT" node --input-type=commonjs - <<'JS'
const data = JSON.parse(process.env.REDACTOR_INPUT);
process.stdout.write(data.GITHUB_TOKEN || "");
JS
)" == test-secret ]] || fail 'redactor must receive the source token'
[[ "$(REDACTOR_INPUT="$REDACTOR_INPUT" node --input-type=commonjs - <<'JS'
const data = JSON.parse(process.env.REDACTOR_INPUT);
process.stdout.write(data.SIGNING_KEY || "");
JS
)" == "$SIGNING_KEY_VALUE" ]] || fail 'redactor must receive the signing key'
[[ "$(REDACTOR_INPUT="$REDACTOR_INPUT" node --input-type=commonjs - <<'JS'
const data = JSON.parse(process.env.REDACTOR_INPUT);
process.stdout.write(data.SIGNING_PASSWORD || "");
JS
)" == "$SIGNING_PASSWORD_VALUE" ]] || fail 'redactor must receive the signing password'

exercise_publish 1 1
grep_array CALLS -q 'git worktree remove' || fail 'failed build must still remove the worktree'

for component in bot api webui; do
  exercise_publish 1 0 main '' '' "$component" 1
  [[ "$BUILD_LINE" != *"--tag ghcr.io/jatmn/jmodguard-${component}:latest"* ]] \
    || fail "$component failed verification moved latest during build"
  grep_array CALLS -q -- "--tag ghcr.io/jatmn/jmodguard-${component}:latest" \
    && fail "$component failed verification promoted latest"
done

stable_plan="$(plan_json manual refs/tags/v1 "$HEAD_SHA" "$BASE_SHA" v1.2.3)"
exercise_publish 1 0 manual '' "$stable_plan" bot 1
grep_array CALLS -q -- '--tag ghcr.io/jatmn/jmodguard-bot:stable' \
  && fail 'failed Stable verification promoted stable'
grep_array CALLS -q -- '--tag ghcr.io/jatmn/jmodguard-bot:latest' \
  && fail 'failed Stable verification promoted latest'
exercise_publish 1 0 manual '' "$stable_plan" bot
verify_line="$(grep_array CALLS -n '^verify bot ' | head -1 | cut -d: -f1)"
sign_line="$(grep_array CALLS -n '^sign bot ' | head -1 | cut -d: -f1)"
latest_line="$(grep_array CALLS -n -- '--tag ghcr.io/jatmn/jmodguard-bot:latest' | head -1 | cut -d: -f1)"
stable_line="$(grep_array CALLS -n -- '--tag ghcr.io/jatmn/jmodguard-bot:stable' | head -1 | cut -d: -f1)"
[[ -n "$verify_line" && -n "$sign_line" && -n "$latest_line" && -n "$stable_line" && "$verify_line" -lt "$sign_line" && "$sign_line" -lt "$latest_line" && "$sign_line" -lt "$stable_line" ]] \
  || fail 'Stable publication must sign before promoting moving pointers'

# Automatic releases build R, not workflow commit H, for every eligible package.
release_plan="$(plan_json release refs/tags/v1.2.3 "$HEAD_SHA" "$BASE_SHA" v1.2.3)"
for component in bot api webui; do
  exercise_publish 0 0 release '' "$release_plan" "$component"
  [[ "$BUILD_LINE" == *"$(staging_ref "$component" "$BASE_SHA")"* ]] \
    || fail "$component release must build the selected release SHA to staging"
  [[ "$BUILD_LINE" != *"--tag ghcr.io/jatmn/jmodguard-${component}:v1.2.3"* ]] \
    || fail "$component release must not push the version tag before signing"
  verify_line="$(grep_array CALLS -n "^verify $component " | cut -d: -f1)"
  sign_line="$(grep_array CALLS -n "^sign $component " | cut -d: -f1)"
  version_line="$(grep_array CALLS -n -- "--tag ghcr.io/jatmn/jmodguard-${component}:v1.2.3" | cut -d: -f1)"
  stable_line="$(grep_array CALLS -n -- "--tag ghcr.io/jatmn/jmodguard-${component}:stable" | cut -d: -f1)"
  [[ -n "$verify_line" && -n "$sign_line" && -n "$version_line" && -n "$stable_line" && "$verify_line" -lt "$sign_line" && "$sign_line" -lt "$version_line" && "$sign_line" -lt "$stable_line" ]] \
    || fail "$component release must sign before promoting version and Stable tags"

  # Reject mismatched source, workflow identity and version before registry login.
  for bad_plan in \
    "$(plan_json release refs/tags/v1.2.3 "$HEAD_SHA" "$HEAD_SHA" v1.2.3)" \
    "$(plan_json release refs/tags/v1.2.3 "$BASE_SHA" "$BASE_SHA" v1.2.3)" \
    "$(plan_json release refs/tags/v1.2.3 "$HEAD_SHA" "$BASE_SHA" v9.9.9)"; do
    : >"$TRACE_FILE"
    if (PLAN_JSON="$bad_plan" publish_component "$component") >/dev/null 2>&1; then
      fail "$component accepted a mismatched release plan"
    fi
    grep -q '^docker ' "$TRACE_FILE" && fail 'invalid release plan reached Docker'
  done
done

reload_publisher
saved_publish_tmp="${TMPDIR:-/tmp}"
publish_scratch_parent="$(mktemp -d "${saved_publish_tmp}/publish-scratch-parent-XXXXXX")"
TMPDIR="$publish_scratch_parent"
export TMPDIR
with_main
GHCR_USERNAME=fixture
GHCR_TOKEN=fixture-token
GITHUB_TOKEN=""
PLAN_JSON="$(plan_json main "" "$HEAD_SHA" "$HEAD_SHA" "")"
export GHCR_USERNAME GHCR_TOKEN GITHUB_TOKEN PLAN_JSON
git() {
  case "$1" in
    rev-parse) printf '%s\n' "$HEAD_SHA" ;;
    status) printf '' ;;
    worktree)
      echo "worktree $2 failed" >&2
      return 1
      ;;
    *) fail "unexpected git $*" ;;
  esac
}
run_docker() {
  if [[ "$1" == login ]]; then
    cat >/dev/null
    return 0
  fi
  fail "unexpected docker $*"
}
read_publication_plan() { printf '%s\n' "$PLAN_JSON"; }
redact_tokens() { :; }
changed_since_publication() { return 0; }
if cleanup_output="$(publish_component api 2>&1)"; then
  fail 'worktree failure must abort publish'
fi
[[ "$cleanup_output" == *'worktree remove failed'* ]] \
  || fail "worktree cleanup must preserve the removal error: $cleanup_output"
if compgen -G "${publish_scratch_parent}/publish-*" >/dev/null; then
  fail "publish scratch must be removed after worktree failure: $(ls -A "$publish_scratch_parent")"
fi
unset -f git
rm -rf "$publish_scratch_parent"
TMPDIR="$saved_publish_tmp"
export TMPDIR

reload_publisher
digest="$(printf 'a%.0s' {1..64})"
run_docker() { printf '%s' "{\"digest\":\"sha256:${digest}\",\"size\":0}"; }
if ( inspect_digest "ghcr.io/jatmn/jmodguard-bot:${HEAD_SHA}" ) >/dev/null 2>&1; then
  fail 'inspect_digest must reject non-positive size'
fi
run_docker() { printf '%s' "{\"digest\":\"sha256:${digest}\",\"size\":9}"; }
got="$(inspect_digest "ghcr.io/jatmn/jmodguard-bot:${HEAD_SHA}")"
assert_eq "$got" "$(printf 'sha256:%s\t%s' "$digest" 9)"

for pair in 'read-only-secret:read-only-secret' '$GITHUB_TOKEN:test-secret'; do
  token="${pair%%:*}"
  expected="${pair#*:}"
  exercise_publish 1 0 main "$token"
  [[ "$GITHUB_TOKEN_SEEN" == "$expected" ]] || fail "source token '$token' must yield '$expected'"
  got="$(REDACTOR_INPUT="$REDACTOR_INPUT" node --input-type=commonjs - <<'JS'
const data = JSON.parse(process.env.REDACTOR_INPUT);
process.stdout.write(data.GITHUB_TOKEN || "");
JS
)"
  [[ "$got" == "$expected" ]] || fail "redactor token '$got' must be '$expected'"
done

exercise_publish 0 0 manual
printf '%s\n' "$BUILD_LINE" | grep -q "$(staging_ref api "$BASE_SHA")" \
  || fail 'manual publication must build the planned SHA to staging even when compare would skip'

for component in bot api webui; do
  JMODGUARD_REPOSITORY_PRIVATE=false exercise_publish 0 0 manual '' '' "$component" 0 current "$BASE_SHA"
  printf '%s\n' "$BUILD_LINE" | grep -q "$(staging_ref "$component" "$BASE_SHA")" \
    || fail "manual SHA publication must still build ${component} to staging"
  grep_array CALLS -q "^verify ${component} " \
    || fail "manual SHA publication must verify ${component} before promotion"
  [[ "$BUILD_LINE" == *"--cache-to type=inline"* ]] \
    || fail "manual publish_component (${component}) must forward mode=manual and export inline cache only"
  [[ "$BUILD_LINE" != *"--cache-to type=registry"* && "$BUILD_LINE" != *"--cache-to=type=registry"* ]] \
    || fail "manual publish_component (${component}) must not export to registry :buildcache"
done

# A historical manual source predates the WebUI package and service launcher.
# Its bot/API images remain publishable for dashboard rollback, while their
# labels cannot claim owner-updater compatibility.
for component in bot api; do
  exercise_publish 0 0 manual '' '' "$component" 0 legacy
  grep_array CALLS -q "^verify ${component} .* legacy$" \
    || fail "historical ${component} must receive the legacy final-image check"
  [[ "$BUILD_LINE" != *'io.jmodguard.launcher-protocol'* ]] \
    || fail "historical ${component} must not claim updater compatibility"
  if ( not_after_from_published_at '2026-10-27T99:00:00Z' ) >/dev/null 2>&1; then
  fail 'invalid publication timestamps must not compute expiry'
fi
printf '%s\n' "$BUILD_LINE" | grep -Eq 'io\.jmodguard\.published-at=[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z' \
    || fail "historical ${component} must label a valid publication timestamp for signing"
  grep_array CALLS -q "^sign ${component} " \
    || fail "historical ${component} must sign before promoting latest"
  grep_array CALLS -q -- "--tag ghcr.io/jatmn/jmodguard-${component}:latest" \
    || fail "verified historical ${component} may still move latest for dashboard rollback"
done
exercise_publish 0 0 manual '' '' webui 0 legacy
[[ -z "$BUILD_LINE" ]] || fail 'historical source must skip the nonexistent WebUI package'
grep_array CALLS -q 'git worktree remove' \
  || fail 'historical WebUI skip must remove the selected source worktree'

reload_publisher
run_docker() {
  case "$1" in
    pull|rm) return 0 ;;
    buildx)
      if [[ "$2" == imagetools && "$*" == *'{{json .Image}}'* ]]; then
        printf '%s' '{"config":{"Entrypoint":[]}}'
        return 0
      fi
      return 0
      ;;
    create)
      [[ "$2" == --entrypoint && "$3" == /usr/local/bin/jmodguard-bot ]] \
        || fail 'historical verifier must inspect the direct-entrypoint image'
      printf '%s\n' legacy-image
      ;;
    cp)
      [[ "$2" == 'legacy-image:/usr/local/bin/jmodguard-bot' ]] \
        || fail "historical verifier requested an updater-only file: $2"
      printf 'historical executable\n' >"$3"
      ;;
    *) fail "unexpected historical verifier command: $*" ;;
  esac
}
# shellcheck disable=SC2218 # defined by sourced scripts/publish-image.sh
verify_published_image bot historical-image "sha256:$(printf 'b%.0s' {1..64})" . legacy

partial_source="$(mktemp -d "${TMPDIR:-/tmp}/partial-source-XXXXXX")"
mkdir -p "$partial_source/scripts"
cp "$root/Dockerfile.bot" "$partial_source/Dockerfile.bot"
cp "$root/scripts/bootstrap-container.sh" "$partial_source/scripts/"
if ( source_image_layout bot "$partial_source" ) >/dev/null 2>&1; then
  fail 'partial service layout must not downgrade to legacy verification'
fi
rm -rf "$partial_source"

reload_publisher
run_git() {
  case "$1" in
    rev-parse) printf '%s\n' "$HEAD_SHA" ;;
    status) printf '' ;;
    *) fail "unexpected git $*" ;;
  esac
}
run_docker() { fail 'invalid plan must not touch docker'; }
with_main
for plan in '[]' '{}' "$(plan_json main "" "$HEAD_SHA" "$BASE_SHA" "")"; do
  PLAN_JSON="$plan"
  read_publication_plan() { printf '%s\n' "$PLAN_JSON"; }
  if ( read_plan main "" "$HEAD_SHA" ) >/dev/null 2>&1; then
    fail "invalid plan must be rejected: $plan"
  fi
done

reload_publisher
digest="$(printf 'a%.0s' {1..64})"
run_docker() { printf '%s' "{\"digest\":\"sha256:${digest}\",\"size\":9}"; }
got="$(inspect_digest "ghcr.io/jatmn/jmodguard-bot:${HEAD_SHA}")"
assert_eq "$got" "$(printf 'sha256:%s\t%s' "$digest" 9)"

git_fixture_scratch="$(mktemp -d "${TMPDIR:-/tmp}/publish-image-git-XXXXXX")"
cleanup_git() { rm -rf "$git_fixture_scratch"; }
trap cleanup_git EXIT
git init -b main "$git_fixture_scratch" >/dev/null
git -C "$git_fixture_scratch" config user.name Fixture
git -C "$git_fixture_scratch" config user.email fixture@example.invalid
mkdir -p "$git_fixture_scratch/src"
echo old >"$git_fixture_scratch/src/lib.rs"
printf 'FROM scratch\nCOPY role /usr/local/bin/jmodguard-bot\n' >"$git_fixture_scratch/Dockerfile.bot"
git -C "$git_fixture_scratch" add .
git -C "$git_fixture_scratch" commit -m base >/dev/null
base="$(git -C "$git_fixture_scratch" rev-parse HEAD)"
git -C "$git_fixture_scratch" tag -a 'release/v1+meta' -m release
git -C "$git_fixture_scratch" remote add origin "$git_fixture_scratch"
fixture_git_root="$git_fixture_scratch"

pushd "$git_fixture_scratch" >/dev/null
reload_publisher
mkdir -p frontend
echo changed >frontend/style.css
git add .
git commit -m change >/dev/null
head="$(git rev-parse HEAD)"
resolved="$(resolve_source manual refs/tags/release/v1+meta "$head")"
assert_eq "$resolved" "$(printf '%s\t%s\n' "$base" 'release-v1-meta')"
resolved="$(resolve_source manual "$base" "$head")"
assert_eq "$resolved" "$(printf '%s\t\n' "$base")"
if ( resolve_source tag refs/tags/release/v1+meta "$head" ) >/dev/null 2>&1; then
  fail 'moved tag must fail in tag mode'
fi
if ( resolve_source manual 'refs/tags/../bad' "$head" ) >/dev/null 2>&1; then
  fail 'bad ref must fail'
fi

oci_config() {
  local revision="$1"
  REVISION="$revision" node --input-type=commonjs - <<'JS'
process.stdout.write(JSON.stringify({
  config: {
    Labels: {
      "org.opencontainers.image.revision": process.env.REVISION,
      "org.opencontainers.image.source": "https://github.com/jatmn/jModGuard",
    },
  },
}));
JS
}

registry_inspect() {
  local ref="$1"
  shift
  if [[ "$ref" == image:latest && "$*" == *--format* ]]; then
    printf '%s' "$(oci_config "$base")"
    return 0
  fi
  if [[ "$*" == *--raw* ]]; then
    [[ "$ref" == image:latest || "$ref" == "image:${base}" ]] || return 1
    printf '%s' '{"schemaVersion":2}'
    return 0
  fi
  return 1
}
published_signature_still_valid() { return 0; }
if changed_since_publication bot "$head" image; then
  fail 'docs-only change must not rebuild bot'
fi
echo changed >src/lib.rs
git add .
git commit -m src >/dev/null
head="$(git rev-parse HEAD)"
mkdir -p docs
echo extra >docs/new.md
git add .
git commit -m docs >/dev/null
head="$(git rev-parse HEAD)"
if ! changed_since_publication bot "$head" image; then
  fail 'src change since last image must rebuild'
fi

# Actual Git diffs, with a complete matching registry publication, distinguish
# component inputs from source copied only to satisfy Cargo workspace layout.
published_signature_still_valid() { return 0; }
while IFS='|' read -r path affected; do
  mkdir -p "$(dirname "$path")"
  echo changed >>"$path"
  git add .
  git commit -m "$path" >/dev/null
  head="$(git rev-parse HEAD)"
  INSPECT_REVISION="$(git rev-parse HEAD~1)"
  registry_inspect() {
    local ref="$1"
    shift
    if [[ "$ref" == image:latest && "$*" == *--format* ]]; then
      oci_config "$INSPECT_REVISION"
    elif [[ "$*" == *--raw* && ( "$ref" == image:latest || "$ref" == "image:${INSPECT_REVISION}" ) ]]; then
      printf '%s' '{"schemaVersion":2}'
    else
      return 1
    fi
  }
  for component in bot api webui; do
    actual=skip
    if changed_since_publication "$component" "$head" image; then actual=build; fi
    expected=skip
    case " $affected " in *" $component "*) expected=build ;; esac
    [[ "$actual" == "$expected" ]] || fail "$component after $path: expected $expected, got $actual"
  done
done <<'CASES'
crates/bot/src/main.rs|bot
crates/api/src/web/api.rs|api
crates/integration-tests/tests/dual_process_smoke.rs|
crates/api/tests/tokenless_startup.rs|
crates/updater/tests/registry.rs|
crates/runtime/src/health.rs|bot api
crates/updater/src/main.rs|bot api
crates/updater/build.rs|bot api
migrations/guild/0016_baseline.sql|bot api
migrations/0023_baseline.sql|bot api
src/lib.rs|bot api
src/db.rs|bot api webui
vendor/tokio-tungstenite/src/lib.rs|bot api
src/db.rs|bot api webui
crates/runtime/Cargo.toml|bot api
Cargo.toml|bot api
Cargo.lock|bot api
rust-toolchain.toml|bot api
LICENSE.md|bot api webui
Dockerfile.bot|bot
Dockerfile.api|api
Dockerfile.webui|webui
.dockerignore|bot api webui
scripts/bootstrap-container.sh|bot api
frontend/style.css|webui
scripts/package-webui.mjs|webui
tools/webui/bun.lock|webui
tools/webui/build.mjs|webui
scripts/publish-image.sh|bot api webui
scripts/select-checks.sh|
scripts/publish-image-test.sh|
docs/INSTALL.md|
CASES

reload_publisher
registry_inspect() {
  printf '%s' "$(oci_config "$(printf 'c%.0s' {1..40})")"
}
skip_source_diff() { return 128; }
if ! changed_since_publication bot "$base" image; then
  fail 'unknown git object must rebuild, not skip or abort'
fi

reload_publisher
published_signature_still_valid() { return 0; }
match_base="$(git rev-parse HEAD)"
echo changed >docs/new.md
git add .
git commit -m docs >/dev/null
head="$(git rev-parse HEAD)"
manifest='{"schemaVersion":2,"config":{"digest":"sha256:fixture"}}'
for case in none:0 different:0 empty:0 match:1; do
  immutable_kind="${case%%:*}"
  expect="${case#*:}"
  registry_inspect() {
    local ref="$1"
    shift
    if [[ "$*" != *--raw* ]]; then
      printf '%s' "$(oci_config "$match_base")"
      return 0
    fi
    if [[ "$ref" == image:latest ]]; then
      printf '%s' "$manifest"
      return 0
    fi
    case "$immutable_kind" in
      none) return 1 ;;
      different) printf '%s' 'different manifest'; return 0 ;;
      empty) printf ''; return 0 ;;
      match) printf '%s' "$manifest"; return 0 ;;
    esac
  }
  rc=0
  if changed_since_publication bot "$head" image; then
    rc=0
  else
    rc=1
  fi
  [[ "$rc" -eq "$expect" ]] || fail "manifest pair $immutable_kind: expected $expect got $rc"
done
newer="$head"

# Partial publication: latest exists, SHA tag missing, must rebuild then skip.
rm -rf "${JMODGUARD_PUBLISH_STATE_DIR:-/tmp/jmodguard-publish-state}"
JMODGUARD_PUBLISH_STATE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/publish-state-partial-XXXXXX")"
export JMODGUARD_PUBLISH_STATE_DIR
reload_publisher
git checkout --detach "$base" >/dev/null 2>&1 || git checkout "$base" >/dev/null
image='ghcr.io/jatmn/jmodguard-bot'
declare -A REGISTRY=()
EXPORTS=0
PLAN_JSON="$(plan_json main "" "$base" "$base" "")"
export PLAN_JSON
with_main
GITHUB_SHA="$base"
HEAD_SHA="$base"
GHCR_USERNAME=fixture
GHCR_TOKEN=fixture-token
GITHUB_TOKEN=""
JMODGUARD_UPDATE_SIGNING_KEY="$SIGNING_KEY_VALUE"
JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD_VALUE"
export GITHUB_SHA GHCR_USERNAME GHCR_TOKEN GITHUB_TOKEN \
  JMODGUARD_UPDATE_SIGNING_KEY JMODGUARD_UPDATE_SIGNING_PASSWORD
registry_inspect() {
  local ref="$1"
  shift
  if [[ -z "${REGISTRY[$ref]:-}" ]]; then
    return 1
  fi
  if [[ "$*" == *--raw* ]]; then
    printf '%s' "${REGISTRY[$ref]}"
    return 0
  fi
  printf '%s' "$(oci_config "$base")"
}
run_git() {
  case "$1" in
    rev-parse) printf '%s\n' "$base" ;;
    status) printf '' ;;
    worktree)
      if [[ "$2" == add ]]; then
        mkdir -p "$4"
        cp "$fixture_git_root/Dockerfile.bot" "$4/Dockerfile.bot"
      elif [[ "$2" == remove ]]; then rm -rf "$4"; fi
      ;;
    *) git "$@" ;;
  esac
}
read_publication_plan() { printf '%s\n' "$PLAN_JSON"; }
redact_tokens() { :; }
record_buildx_tag() {
  local prev="" arg
  for arg in "$@"; do
    if [[ "$prev" == --tag ]]; then
      REGISTRY["$arg"]="$manifest"
    fi
    prev="$arg"
  done
}
record_imagetools_promote() {
  local prev="" arg
  for arg in "$@"; do
    if [[ "$prev" == --tag ]]; then
      REGISTRY["$arg"]="$manifest"
    fi
    prev="$arg"
  done
}
published_signature_still_valid() { return 0; }
run_docker() {
  [[ "$1" != --deadline ]] || shift 2
  if [[ "$1" == login ]]; then cat >/dev/null; return 0; fi
  if [[ "$1 $2 $3" == 'buildx imagetools create' ]]; then
    record_imagetools_promote "$@"
    return 0
  fi
  if [[ "$1 $2" == 'buildx imagetools' ]]; then
    if [[ "$*" == *'{{json .Image}}'* ]]; then
      printf '%s' '{"config":{"Labels":{"io.jmodguard.published-at":"2026-10-27T12:00:00Z","org.opencontainers.image.revision":"abc"},"Entrypoint":["/bin/sh","/usr/local/bin/jmodguard-bootstrap"]}}'
      return 0
    fi
    printf '{"digest":"sha256:%064d","size":10}\n' 0
    return 0
  fi
  if [[ "$1" == buildx && "$2" == build ]]; then
    EXPORTS=$((EXPORTS + 1))
    local prev="" arg
    for arg in "$@"; do
      if [[ "$prev" == --metadata-file ]]; then
        printf '{"containerimage.digest":"sha256:%064d"}\n' 0 >"$arg"
      fi
      prev="$arg"
    done
    record_buildx_tag "$@"
    if [[ "$EXPORTS" -eq 1 ]]; then
      publish_fail 'docker failed: buildx build'
    fi
    return 0
  fi
  return 0
}
verify_published_image() { :; }
verify_image_runtime_configuration() { :; }
sign_published_digest() { :; }
registry_promote_tag() {
  run_docker buildx imagetools create "$@" || return 1
}
if ( publish_component bot ) >/dev/null 2>&1; then
  fail 'first partial build must fail'
fi
# Subshell cannot keep REGISTRY updates; replay the first-push side effect.
REGISTRY["$(staging_ref bot "$base")"]="$manifest"
REGISTRY["${image}:latest"]="$manifest"
EXPORTS=1
[[ -z "${REGISTRY[${image}:${base}]:-}" ]] || fail 'failed first push must not record the SHA tag'
publish_component bot
[[ "${REGISTRY[${image}:${base}]:-}" == "${REGISTRY[${image}:latest]:-}" ]] || fail 'retry must repair the SHA tag'
[[ "$EXPORTS" -eq 2 ]] || fail "partial repair expected 2 exports, got $EXPORTS"
publish_component bot
[[ "$EXPORTS" -eq 2 ]] || fail 'matching latest and SHA tags must skip a third build'

# Retried job must republish its planned SHA even if latest now points at a newer commit.
reload_publisher
verify_published_image() { :; }
sign_published_digest() { :; }
EXPORTS=0
PLAN_JSON="$(plan_json main "" "$base" "$base" "")"
export PLAN_JSON
with_main
GITHUB_SHA="$base"
GITHUB_RUN_ATTEMPT=2
HEAD_SHA="$base"
GHCR_USERNAME=fixture
GHCR_TOKEN=fixture-token
GITHUB_TOKEN=""
JMODGUARD_UPDATE_SIGNING_KEY="$SIGNING_KEY_VALUE"
JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD_VALUE"
export GITHUB_SHA GITHUB_RUN_ATTEMPT GHCR_USERNAME GHCR_TOKEN GITHUB_TOKEN
registry_inspect() {
  local ref="$1"
  shift
  case "$ref" in
    "${image}:latest"|"${image}:${newer}")
      if [[ "$*" == *--raw* ]]; then
        printf '%s' '{"schemaVersion":2}'
        return 0
      fi
      printf '%s' "$(oci_config "$newer")"
      return 0
      ;;
    *) return 1 ;;
  esac
}
run_git() {
  case "$1" in
    rev-parse) printf '%s\n' "$base" ;;
    status) printf '' ;;
    worktree)
      if [[ "$2" == add ]]; then
        mkdir -p "$4"
        cp "$fixture_git_root/Dockerfile.bot" "$4/Dockerfile.bot"
      elif [[ "$2" == remove ]]; then rm -rf "$4"; fi
      ;;
    *) git "$@" ;;
  esac
}
read_publication_plan() { printf '%s\n' "$PLAN_JSON"; }
redact_tokens() { :; }
run_docker() {
  [[ "$1" != --deadline ]] || shift 2
  if [[ "$1" == login ]]; then cat >/dev/null; return 0; fi
  if [[ "$1 $2 $3" == 'buildx imagetools create' ]]; then
    record_imagetools_promote "$@"
    return 0
  fi
  if [[ "$1 $2" == 'buildx imagetools' ]]; then
    if [[ "$*" == *'{{json .Image}}'* ]]; then
      printf '%s' '{"config":{"Labels":{"io.jmodguard.published-at":"2026-10-27T12:00:00Z","org.opencontainers.image.revision":"abc"},"Entrypoint":["/bin/sh","/usr/local/bin/jmodguard-bootstrap"]}}'
      return 0
    fi
    printf '{"digest":"sha256:%064d","size":10}\n' 0
    return 0
  fi
  if [[ "$1" == buildx && "$2" == build ]]; then
    EXPORTS=$((EXPORTS + 1))
    local prev="" arg
    for arg in "$@"; do
      if [[ "$prev" == --metadata-file ]]; then
        printf '{"containerimage.digest":"sha256:%064d"}\n' 0 >"$arg"
      fi
      prev="$arg"
    done
    record_buildx_tag "$@"
    return 0
  fi
  return 0
}
verify_published_image() { :; }
verify_image_runtime_configuration() { :; }
sign_published_digest() { :; }
registry_promote_tag() {
  run_docker buildx imagetools create "$@" || return 1
}
publish_component bot
[[ "$EXPORTS" -eq 1 ]] || fail "retried job must rebuild, got $EXPORTS exports"

popd >/dev/null

reload_publisher
FAIL_SIGN=0
JMODGUARD_UPDATE_SIGNING_KEY=""
JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD_VALUE"
if exercise_publish 1 >/dev/null 2>&1; then
  fail 'missing signing key must fail publication'
fi
grep_array CALLS -q 'docker buildx imagetools create' \
  && fail 'missing signing key must not promote tags'

reload_publisher
JMODGUARD_UPDATE_SIGNING_KEY="$SIGNING_KEY_VALUE"
JMODGUARD_UPDATE_SIGNING_PASSWORD=""
if exercise_publish 1 >/dev/null 2>&1; then
  fail 'missing signing password must fail publication'
fi
grep_array CALLS -q 'docker buildx imagetools create' \
  && fail 'missing signing password must not promote tags'

FAIL_SIGN=1
JMODGUARD_UPDATE_SIGNING_KEY="$SIGNING_KEY_VALUE"
JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD_VALUE"
if exercise_publish 1 >/dev/null 2>&1; then
  fail 'failed signing must fail publication'
fi
grep_array CALLS -q 'docker buildx imagetools create' \
  && fail 'failed signing must not promote tags'
FAIL_SIGN=0
unset JMODGUARD_UPDATE_SIGNING_KEY JMODGUARD_UPDATE_SIGNING_PASSWORD

# Split build/sign phases must fail closed without state or promotion.
reload_publisher
mock_publish_helpers
FAIL_RUNTIME=1
FAIL_VERIFY=0
PROMOTE_CREATE_ATTEMPTS=0
MOCK_PROMOTE_FAIL_ON=""
phase_state_dir="$(mktemp -d "${TMPDIR:-/tmp}/publish-phase-state-XXXXXX")"
JMODGUARD_PUBLISH_STATE_DIR="$phase_state_dir"
export JMODGUARD_PUBLISH_STATE_DIR
JMODGUARD_PUBLISH_PHASE=build
export JMODGUARD_PUBLISH_PHASE
with_main
GHCR_USERNAME=publisher
GHCR_TOKEN=test-secret
GITHUB_TOKEN=""
PLAN_JSON="$(plan_json main "" "$HEAD_SHA" "$HEAD_SHA" "")"
export GHCR_USERNAME GHCR_TOKEN GITHUB_TOKEN PLAN_JSON
changed_since_publication() { return 0; }
if ( publish_component api ) >/dev/null 2>&1; then
  fail 'build phase must fail when runtime verification fails'
fi
[[ -f "$phase_state_dir/api.json" ]] && fail 'build phase must not write publish state after runtime verification failure'
load_trace
grep_array CALLS -q 'docker buildx imagetools create' \
  && fail 'build phase must not promote tags when verification fails'
rm -rf "$phase_state_dir"
unset JMODGUARD_PUBLISH_PHASE FAIL_RUNTIME

reload_publisher
mock_publish_helpers
FAIL_RUNTIME=0
FAIL_VERIFY=0
FAIL_SIGN=0
PROMOTE_CREATE_ATTEMPTS=0
phase_state_dir="$(mktemp -d "${TMPDIR:-/tmp}/publish-phase-state-XXXXXX")"
JMODGUARD_PUBLISH_STATE_DIR="$phase_state_dir"
export JMODGUARD_PUBLISH_STATE_DIR
JMODGUARD_PUBLISH_PHASE=build
export JMODGUARD_PUBLISH_PHASE
with_main
GHCR_USERNAME=publisher
GHCR_TOKEN=test-secret
GITHUB_TOKEN=""
PLAN_JSON="$(plan_json main "" "$HEAD_SHA" "$HEAD_SHA" "")"
export GHCR_USERNAME GHCR_TOKEN GITHUB_TOKEN PLAN_JSON
changed_since_publication() { return 0; }
( publish_component api ) >/dev/null 2>&1 || fail 'build phase must succeed before sign regression'
[[ -f "$phase_state_dir/api.json" ]] || fail 'build phase must persist publish state for signing'
: >"$TRACE_FILE"
JMODGUARD_PUBLISH_PHASE=sign
export JMODGUARD_PUBLISH_PHASE
FAIL_SIGN=1
if ( publish_component api ) >/dev/null 2>&1; then
  fail 'sign phase must fail when cosign sign fails'
fi
load_trace
grep_array CALLS -q 'docker buildx imagetools create' \
  && fail 'sign phase must not promote tags when signing fails'
rm -rf "$phase_state_dir"
unset JMODGUARD_PUBLISH_PHASE FAIL_SIGN

reload_publisher
mock_publish_helpers
handoff_dir="$(mktemp -d "${TMPDIR:-/tmp}/publish-handoff-XXXXXX")"
JMODGUARD_PUBLISH_STATE_DIR="$handoff_dir"
export JMODGUARD_PUBLISH_STATE_DIR
write_publish_handoff api false
JMODGUARD_PUBLISH_PHASE=sign
export JMODGUARD_PUBLISH_PHASE
with_main
output="$(publish_component api 2>&1)" || fail 'sign phase must succeed when handoff marks no verified image'
[[ "$output" == *'skipping promotion'* ]] || fail "expected sign skip message, got: $output"
[[ -f "$handoff_dir/api.json" ]] && fail 'sign skip must not require component state file'
rm -rf "$handoff_dir"
unset JMODGUARD_PUBLISH_PHASE JMODGUARD_PUBLISH_STATE_DIR

# Sign phase must derive digest and promotion targets from the plan and registry, not build state.
reload_publisher
eval "$(declare -f run_docker | sed '1s/^run_docker/real_run_docker/')"
mock_publish_helpers
FAIL_SIGN=0
trusted_sign_dir="$(mktemp -d "${TMPDIR:-/tmp}/publish-trusted-sign-XXXXXX")"
JMODGUARD_PUBLISH_STATE_DIR="$trusted_sign_dir"
export JMODGUARD_PUBLISH_STATE_DIR
FORGED_SHA="$(printf 'f%.0s' {1..40})"
FORGED_DIGEST="sha256:$(printf 'f%.0s' {1..64})"
TRUSTED_STAGING="$(staging_ref api)"
write_publish_state api "$(COMPONENT=api IMAGE=ghcr.io/jatmn/jmodguard-api SHA="$FORGED_SHA" LABEL="" MODE=main CHANNEL="" DIGEST="$FORGED_DIGEST" STAGING_REF="$TRUSTED_STAGING" node --input-type=commonjs - <<'JS'
process.stdout.write(JSON.stringify({
  component: process.env.COMPONENT,
  image: process.env.IMAGE,
  sha: process.env.SHA,
  label: process.env.LABEL,
  mode: process.env.MODE,
  channel: process.env.CHANNEL,
  published_digest: process.env.DIGEST,
  staging_ref: process.env.STAGING_REF,
}));
JS
)"
write_publish_handoff api true "$MOCK_BUILD_DIGEST"
JMODGUARD_PUBLISH_PHASE=sign
export JMODGUARD_PUBLISH_PHASE
with_main
GHCR_USERNAME=publisher
GHCR_TOKEN=test-secret
GITHUB_TOKEN=""
PLAN_JSON="$(plan_json main "" "$HEAD_SHA" "$HEAD_SHA" "")"
JMODGUARD_UPDATE_SIGNING_KEY="$SIGNING_KEY_VALUE"
JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD_VALUE"
export GHCR_USERNAME GHCR_TOKEN GITHUB_TOKEN PLAN_JSON \
  JMODGUARD_UPDATE_SIGNING_KEY JMODGUARD_UPDATE_SIGNING_PASSWORD
if ( publish_component api ) >/dev/null 2>&1; then
  fail 'sign phase must reject build state that disagrees with the trusted publication plan'
fi
rm -f "$trusted_sign_dir/api.json"
: >"$TRACE_FILE"
( publish_component api ) >/dev/null 2>&1 || fail 'sign phase must succeed from trusted plan and registry without build state'
load_trace
grep_array CALLS -q "^sign api ghcr.io/jatmn/jmodguard-api ${MOCK_BUILD_DIGEST}$" \
  || fail 'sign phase must sign the registry digest for the trusted staging reference'
grep_array CALLS -q "@${MOCK_BUILD_DIGEST}" \
  || fail 'sign phase must promote the trusted registry digest, not forged build state'
grep_array CALLS -q -- "--tag ghcr.io/jatmn/jmodguard-api:${HEAD_SHA}" \
  || fail 'sign phase must promote tags derived from the publication plan SHA'
grep_array CALLS -q -- "--tag ghcr.io/jatmn/jmodguard-api:${FORGED_SHA}" \
  && fail 'sign phase must not promote tags from forged build state'

# The real sign phase must authenticate before inspecting staging. If a later
# component cannot be signed, the earlier component's queued tags stay put.
(
  mkdir "$trusted_sign_dir/bot"
  JMODGUARD_PUBLISH_STATE_DIR="$trusted_sign_dir/bot" write_publish_handoff bot true "$MOCK_BUILD_DIGEST"
  JMODGUARD_DEFER_PROMOTION=1
  eval "$(declare -f run_docker | sed '1s/^run_docker/mock_sign_docker/')"
  run_docker() {
    local -a original=("$@")
    [[ "$1" != --deadline ]] || shift 2
    if [[ "$*" == "buildx imagetools inspect $TRUSTED_STAGING --format {{json .Manifest}}" ]]; then
      real_run_docker "${original[@]}"
    else
      mock_sign_docker "$@"
    fi
  }
  cat >"$trusted_sign_dir/docker" <<'SH'
#!/bin/bash
set -euo pipefail
printf 'staging lookup\n' >>"$TRACE_FILE"
[[ "$(grep -c '^docker login ' "$TRACE_FILE")" == 2 ]] \
  || { echo 'unauthorized: authenticate before inspecting staging' >&2; exit 1; }
attempt="$(grep -c '^staging lookup$' "$TRACE_FILE")"
case "$lookup_case:$attempt" in
  recovery:1)
    echo 'unexpected status from HEAD request: 503 Service Unavailable (private diagnostic)' >&2
    exit 1 ;;
  recovery:2)
    echo 'failed to do request: TLS handshake timeout (private diagnostic)' >&2
    exit 1 ;;
  stall:1)
    exec sleep 4 ;;
  absent:1)
    echo "$TRUSTED_STAGING: not found" >&2
    exit 1 ;;
  absent:*)
    echo "unexpected status from GET request to https://ghcr.io/v2/jatmn/jmodguard-api/manifests/${TRUSTED_STAGING##*:}: 404 Not Found" >&2
    exit 1 ;;
  authorization:*)
    echo 'unexpected status from HEAD request: 401 Unauthorized (private diagnostic)' >&2
    exit 1 ;;
  bearer-scope:*)
    echo 'insufficient_scope: authorization failed (private diagnostic)' >&2
    exit 1 ;;
  invalid:*)
    printf '%s\n' 'private diagnostic'
    exit 0 ;;
  decode:*)
    echo "invalid character 'p' looking for beginning of value (private diagnostic)" >&2
    exit 1 ;;
  mismatch:*)
    printf '{"digest":"%s","size":10}\n' "$FORGED_DIGEST"
    exit 0 ;;
esac
printf '{"digest":"%s","size":10}\n' "$MOCK_BUILD_DIGEST"
SH
  chmod +x "$trusted_sign_dir/docker"
  export PATH="$trusted_sign_dir:$PATH"
  export TRACE_FILE TRUSTED_STAGING FORGED_DIGEST MOCK_BUILD_DIGEST lookup_case
  timeout() {
    if [[ "$1 $2 $3" == '--kill-after=5s 30s docker' && "${7:-}" == "$TRUSTED_STAGING" ]]; then
      command timeout --kill-after=1s 1s "${@:3}"
    else
      command timeout "$@"
    fi
  }
  sleep() { printf 'sleep %s\n' "$1" >>"$TRACE_FILE"; }

  for lookup_case in recovery stall absent authorization bearer-scope invalid decode mismatch; do
    : >"$TRACE_FILE"
    if lookup_output="$(
      exec 2>&1
      JMODGUARD_PUBLISH_STATE_DIR="$trusted_sign_dir/bot" publish_component bot || exit $?
      publish_component api || exit $?
      finish_deferred_promotions
    )"; then
      [[ "$lookup_case" == recovery || "$lookup_case" == stall ]] || fail "$lookup_case must prevent tag promotion"
      grep -q "^sign api ghcr.io/jatmn/jmodguard-api ${MOCK_BUILD_DIGEST}$" "$TRACE_FILE" \
        || fail 'recovered lookup must sign the verified digest'
      for component in bot api; do
        grep -Fq -- "--tag ghcr.io/jatmn/jmodguard-${component}:latest " "$TRACE_FILE" \
          || fail "successful deferred finish must promote $component"
      done
    else
      [[ "$lookup_case" != recovery && "$lookup_case" != stall ]] \
        || fail "authenticated retry did not recover ($lookup_case): $lookup_output"
      grep -q '^sign bot ' "$TRACE_FILE" || fail 'earlier component must reach signing before the failure'
      if grep -Eq '^sign api |^docker buildx imagetools create ' "$TRACE_FILE"; then
        fail "$lookup_case must prevent signing the failed image and moving any queued tags"
      fi
    fi
    case "$lookup_case" in
      recovery) expected='retryable registry or transport error'; attempts=3 ;;
      stall) expected='retryable registry or transport error'; attempts=2 ;;
      absent) expected='manifest absent'; attempts=3 ;;
      authorization|bearer-scope) expected='authorization failed'; attempts=1 ;;
      invalid|decode) expected='invalid manifest metadata'; attempts=1 ;;
      mismatch) expected='expected verified digest'; attempts=1 ;;
    esac
    [[ "$lookup_output" == *"api:"*"${TRUSTED_STAGING}"*"$expected"* ]] \
      || fail "expected component, reference, and $expected: $lookup_output"
    [[ "$lookup_output" != *'private diagnostic'* ]] || fail 'registry details must not leak into the sign log'
    assert_eq "$(grep -c '^staging lookup$' "$TRACE_FILE")" "$attempts"
  done
)
rm -rf "$trusted_sign_dir"
unset JMODGUARD_PUBLISH_PHASE JMODGUARD_PUBLISH_STATE_DIR

# Signing interrupted before deferred promotion must be retryable without rebuilding.
reload_publisher
mock_publish_helpers
FAIL_SIGN=0
sign_retry_dir="$(mktemp -d "${TMPDIR:-/tmp}/publish-sign-retry-XXXXXX")"
JMODGUARD_PUBLISH_STATE_DIR="$sign_retry_dir"
export JMODGUARD_PUBLISH_STATE_DIR
GITHUB_RUN_ID=424242
export GITHUB_RUN_ID
JMODGUARD_PUBLISH_PHASE=build
export JMODGUARD_PUBLISH_PHASE
with_main
GHCR_USERNAME=publisher
GHCR_TOKEN=test-secret
GITHUB_TOKEN=""
GITHUB_RUN_ATTEMPT=1
PLAN_JSON="$(plan_json main "" "$HEAD_SHA" "$HEAD_SHA" "")"
export GHCR_USERNAME GHCR_TOKEN GITHUB_TOKEN PLAN_JSON GITHUB_RUN_ATTEMPT
unset JMODGUARD_UPDATE_SIGNING_KEY JMODGUARD_UPDATE_SIGNING_PASSWORD
changed_since_publication() { return 0; }
( publish_component api ) >/dev/null 2>&1 || fail 'build phase must stage the image before sign retry'
: >"$TRACE_FILE"
JMODGUARD_PUBLISH_PHASE=sign
JMODGUARD_DEFER_PROMOTION=1
export JMODGUARD_PUBLISH_PHASE JMODGUARD_DEFER_PROMOTION
JMODGUARD_UPDATE_SIGNING_KEY="$SIGNING_KEY_VALUE"
JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD_VALUE"
export JMODGUARD_UPDATE_SIGNING_KEY JMODGUARD_UPDATE_SIGNING_PASSWORD
# Exit this shell after signing, losing its in-memory queue before finish.
( publish_component api ) >/dev/null 2>&1 || fail 'first deferred sign must succeed'
grep -q '^sign api ' "$TRACE_FILE" || fail 'interrupted attempt must reach signing'
grep -q '^docker buildx imagetools create ' "$TRACE_FILE" \
  && fail 'interrupted signing must not promote tags'
[[ -s "$sign_retry_dir/api.json" ]] || fail 'interrupted signing must retain build state'
: >"$TRACE_FILE"
GITHUB_RUN_ATTEMPT=2
export GITHUB_RUN_ATTEMPT
(
  publish_component api
  grep -q '^docker buildx imagetools create ' "$TRACE_FILE" \
    && fail 'retry must defer tag writes until finish'
  [[ -s "$sign_retry_dir/api.json" ]] || fail 'retry must retain state until finish'
  finish_deferred_promotions
) >/dev/null 2>&1 || fail 'sign retry must succeed using the staged registry digest'
load_trace
grep_array CALLS -q 'docker buildx build' \
  && fail 'sign retry must not rebuild the image'
grep_array CALLS -q "^sign api ghcr.io/jatmn/jmodguard-api ${MOCK_BUILD_DIGEST}$" \
  || fail 'sign retry must sign the staged registry digest'
for tag in "$HEAD_SHA" latest; do
  grep '^docker buildx imagetools create ' "$TRACE_FILE" | grep -Fq -- ":${tag} " \
    || fail "retry must promote ${tag} after finish"
done
[[ ! -e "$sign_retry_dir/api.json" ]] || fail 'successful finish must clear build state'
rm -rf "$sign_retry_dir"
unset JMODGUARD_PUBLISH_PHASE JMODGUARD_PUBLISH_STATE_DIR JMODGUARD_DEFER_PROMOTION GITHUB_RUN_ID GITHUB_RUN_ATTEMPT

# Historical WebUI sources without an independent package must skip signing cleanly.
reload_publisher
mock_publish_helpers
registry_inspect() {
  printf 'registry inspect %s\n' "$*" >>"$TRACE_FILE"
  return 1
}
legacy_webui_dir="$(mktemp -d "${TMPDIR:-/tmp}/publish-webui-legacy-XXXXXX")"
JMODGUARD_PUBLISH_STATE_DIR="$legacy_webui_dir"
export JMODGUARD_PUBLISH_STATE_DIR
run_git() {
  printf 'git %s\n' "$*" >>"$TRACE_FILE"
  case "$1" in
    rev-parse) printf '%s\n' "$HEAD_SHA" ;;
    status) printf '' ;;
    worktree)
      if [[ "$2" == add ]]; then
        mkdir -p "$4"
      elif [[ "$2" == remove ]]; then
        rm -rf "$4"
      fi
      ;;
    *) fail "unexpected git $*" ;;
  esac
}
JMODGUARD_PUBLISH_PHASE=build
export JMODGUARD_PUBLISH_PHASE
with_main
GHCR_USERNAME=publisher
GHCR_TOKEN=test-secret
GITHUB_TOKEN=""
PLAN_JSON="$(plan_json main "" "$HEAD_SHA" "$HEAD_SHA" "")"
export GHCR_USERNAME GHCR_TOKEN GITHUB_TOKEN PLAN_JSON
output="$(publish_component webui 2>&1)" || fail 'legacy WebUI build must skip cleanly'
[[ "$output" == *'predates the independent WebUI package'* ]] \
  || fail "unexpected legacy WebUI build message: $output"
grep -Fxq 'registry inspect ghcr.io/jatmn/jmodguard-webui:latest --format {{json .Image}}' "$TRACE_FILE" \
  || fail 'legacy WebUI build must handle a missing latest image'
[[ -f "$legacy_webui_dir/handoff.json" ]] || fail 'legacy WebUI skip must write handoff metadata'
HANDOFF_JSON="$(cat "$legacy_webui_dir/handoff.json")"
HANDOFF_JSON="$HANDOFF_JSON" node --input-type=commonjs -e \
  'process.exit(JSON.parse(process.env.HANDOFF_JSON).sign === false ? 0 : 2)' \
  || fail 'legacy WebUI skip must mark sign:false in handoff'
JMODGUARD_PUBLISH_PHASE=sign
export JMODGUARD_PUBLISH_PHASE
output="$(publish_component webui 2>&1)" || fail 'legacy WebUI sign phase must skip cleanly'
[[ "$output" == *'skipping promotion'* ]] || fail "expected sign skip for legacy WebUI, got: $output"
rm -rf "$legacy_webui_dir"
unset JMODGUARD_PUBLISH_PHASE JMODGUARD_PUBLISH_STATE_DIR

reload_publisher
JMODGUARD_UPDATE_SIGNING_KEY="$SIGNING_KEY_VALUE"
JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD_VALUE"
capture_signing_secrets
assert_signing_secrets_not_in_environ
_JMG_SIGNING_KEY=""
_JMG_SIGNING_PASSWORD=""

reload_publisher
WRONG_SIGNING_DIR="$(mktemp -d "${TMPDIR:-/tmp}/wrong-signing-XXXXXX")"
# shellcheck disable=SC2218 # invokes real cosign binary before later test mock
COSIGN_PASSWORD="$TEST_SIGNING_PASSWORD" command cosign generate-key-pair --output-key-prefix "$WRONG_SIGNING_DIR/wrong"
JMODGUARD_UPDATE_SIGNING_KEY="$(<"$WRONG_SIGNING_DIR/wrong.key")"
JMODGUARD_UPDATE_SIGNING_PASSWORD="$TEST_SIGNING_PASSWORD"
if exercise_publish 1 >/dev/null 2>&1; then
  fail 'mismatched signing key must fail before image build'
else
  :
fi
if grep_array CALLS -q 'docker buildx build'; then
  fail 'mismatched signing key must not build images'
fi
rm -rf "$WRONG_SIGNING_DIR"
unset JMODGUARD_UPDATE_SIGNING_KEY JMODGUARD_UPDATE_SIGNING_PASSWORD

reload_publisher
assert_eq "$(redact_tokens 'a%b' $'c\nd' 'secret-key' 'secret-pass')" \
  $'::add-mask::a%25b\n::add-mask::c%0Ad\n::add-mask::secret-key\n::add-mask::secret-pass'
trace="$(redact_tokens 'a%b' $'c\nd' 'secret-key' 'secret-pass')"
printf '%s' "$trace" | grep -v '^::add-mask::' | grep -Eq 'secret-key|secret-pass' \
  && fail 'redactor output must not echo signing secrets outside masking'

reload_publisher
run_docker() {
  [[ "$*" == *'{{json .Image}}'* ]] \
    || fail 'image_published_at must read Buildx Image JSON'
  printf '%s' '{"config":{"Labels":{"io.jmodguard.published-at":"2026-10-27T17:00:00Z"}}}'
}
got="$(image_published_at "ghcr.io/jatmn/jmodguard-bot@sha256:$(printf 'a%.0s' {1..64})")"
assert_eq "$got" "2026-10-27T17:00:00Z"
assert_eq "$(not_after_from_published_at "$got")" "2027-10-28T17:00:00Z"

reload_publisher
# shellcheck disable=SC2034 # read through grep_array's nameref
readarray -d '' -t legacy_sign_args < <(build_args bot "$HEAD_SHA" "" . stable legacy "$(staging_ref bot)")
grep_array legacy_sign_args -Eq 'io\.jmodguard\.published-at=[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z' \
  || fail 'legacy builds must carry a valid publication timestamp for signing'
grep_array legacy_sign_args -q 'io.jmodguard.launcher-protocol=1' \
  && fail 'legacy builds must not claim updater compatibility'

grep -q 'BEGIN PUBLIC KEY' "$root/deploy/update-signing.pub" \
  || fail 'deploy/update-signing.pub must contain the committed production cosign public key'
PROD_SIGNING_FINGERPRINT="$(openssl pkey -pubin -in "$root/deploy/update-signing.pub" -outform DER | openssl dgst -sha256 | awk '{print $2}')"
assert_eq "$PROD_SIGNING_FINGERPRINT" "d36f7ae0529b99c64f662c319855648309c7e0d6f92895b777193bae52136d17" \
  || fail 'deploy/update-signing.pub fingerprint changed unexpectedly'

reload_publisher
COSIGN_TRACE="$PUBLISH_TEST_TRACE_DIR/cosign-commands.args"
: >"$COSIGN_TRACE"
run_cosign() {
  # Prefix each call with its argument count to retain command boundaries too.
  printf '%s\0' "$#" "$@" >>"$COSIGN_TRACE"
}
run_docker() {
  if [[ "$1 $2" == 'buildx imagetools' ]]; then
    if [[ "$*" == *'{{json .Image}}'* ]]; then
      printf '%s' '{"config":{"Labels":{"io.jmodguard.published-at":"2026-10-27T17:00:00Z"}}}'
      return 0
    fi
    printf '{"digest":"sha256:%064d","size":10}\n' 1
    return 0
  fi
  return 0
}
PROD_SIGN_DIGEST="sha256:$(printf 'a%.0s' {1..64})"
PROD_SIGN_IMAGE=ghcr.io/jatmn/jmodguard-bot
PROD_SIGN_SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/prod-sign-XXXXXX")"
JMODGUARD_UPDATE_SIGNING_KEY="$SIGNING_KEY_VALUE"
JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD_VALUE"
capture_signing_secrets
persist_signing_secrets_to_files "$PROD_SIGN_SCRATCH"
assert_signing_secrets_not_in_environ
PROD_SIGN_KEY_FILE="${PROD_SIGN_SCRATCH}/signing.key"
sign_published_digest bot "$PROD_SIGN_IMAGE" "$PROD_SIGN_DIGEST"
rm -rf "$PROD_SIGN_SCRATCH"
PROD_SIGN_REF="${PROD_SIGN_IMAGE}@${PROD_SIGN_DIGEST}"
expected_sign_argv=(sign --yes --key "$PROD_SIGN_KEY_FILE"
  -a 'io.jmodguard.not-after=2027-10-28T17:00:00Z' "$PROD_SIGN_REF")
expected_verify_argv=(verify --key "$TEST_SIGNING_PUBLIC_KEY" "$PROD_SIGN_REF")
expected_cosign_trace="$PUBLISH_TEST_TRACE_DIR/expected-cosign-commands.args"
printf '%s\0' "${#expected_sign_argv[@]}" "${expected_sign_argv[@]}" \
  "${#expected_verify_argv[@]}" "${expected_verify_argv[@]}" >"$expected_cosign_trace"
cmp -s "$COSIGN_TRACE" "$expected_cosign_trace" \
  || fail 'production signing must pass the expected separate arguments to cosign sign and verify'
_JMG_SIGNING_KEY=""
_JMG_SIGNING_PASSWORD=""

reload_publisher
runtime_image_json() {
  local component="$1" layout="${2:-current}"
  if [[ "$layout" == legacy ]]; then
    printf '%s' '{"config":{"Labels":{"org.opencontainers.image.revision":"abc"},"Entrypoint":[]}}'
  elif [[ "$component" == webui ]]; then
    printf '%s' '{"config":{"Labels":{"org.opencontainers.image.revision":"abc"},"Entrypoint":[]}}'
  else
    printf '%s' '{"config":{"Labels":{"org.opencontainers.image.revision":"abc"},"Entrypoint":["/bin/sh","/usr/local/bin/jmodguard-bootstrap"]}}'
  fi
}
run_docker() {
  if [[ "$1 $2" == 'buildx imagetools' && "$*" == *'{{json .Image}}'* ]]; then
    printf '%s' "$(runtime_image_json "$RUNTIME_TEST_COMPONENT" "$RUNTIME_TEST_LAYOUT")"
    return 0
  fi
  return 0
}
for RUNTIME_TEST_COMPONENT in bot api; do
  RUNTIME_TEST_LAYOUT=current
  verify_image_runtime_configuration "$RUNTIME_TEST_COMPONENT" 'ghcr.io/jatmn/jmodguard-bot@sha256:deadbeef' current \
    || fail "${RUNTIME_TEST_COMPONENT} current layout entrypoint must match Dockerfile"
done
RUNTIME_TEST_COMPONENT=webui
RUNTIME_TEST_LAYOUT=current
verify_image_runtime_configuration webui 'ghcr.io/jatmn/jmodguard-webui@sha256:deadbeef' current \
  || fail 'webui scratch image must have no entrypoint'
RUNTIME_TEST_COMPONENT=bot
RUNTIME_TEST_LAYOUT=legacy
verify_image_runtime_configuration bot 'ghcr.io/jatmn/jmodguard-bot@sha256:deadbeef' legacy \
  || fail 'legacy service images must have no entrypoint'
RUNTIME_TEST_LAYOUT=current
run_docker() {
  if [[ "$1 $2" == 'buildx imagetools' && "$*" == *'{{json .Image}}'* ]]; then
    printf '%s' '{"config":{"Labels":{"org.opencontainers.image.revision":"abc"},"Entrypoint":["/wrong"]}}'
    return 0
  fi
  return 0
}
if verify_image_runtime_configuration bot 'ghcr.io/jatmn/jmodguard-bot@sha256:deadbeef' current 2>/dev/null; then
  fail 'mismatched entrypoint must fail runtime configuration'
fi

(
  reload_publisher
  verify_fixture="$(mktemp -d "${TMPDIR:-/tmp}/publish-verify-XXXXXX")"
  trap 'rm -rf "$verify_fixture"' EXIT
  image_fixture="$verify_fixture/image"
  context="$verify_fixture/context"
  mkdir -p "$image_fixture/bin" "$image_fixture/share/jmodguard" \
    "$image_fixture/webui" "$context/dist/webui"
  printf 'service executable\n' >"$image_fixture/bin/jmodguard-bot"
  printf 'launcher executable\n' >"$image_fixture/bin/jmodguard-launcher"
  printf '<p>Packaged WebUI</p>\n' >"$context/dist/webui/index.html"
  cp "$context/dist/webui/index.html" "$image_fixture/webui/index.html"

  write_image_inventory() {
    (cd "$image_fixture" && sha256sum bin/jmodguard-bot bin/jmodguard-launcher) \
      >"$image_fixture/share/jmodguard/files.sha256"
  }
  run_docker() {
    case "$1" in
      pull|rm) return 0 ;;
      create) printf '%s\n' current-image ;;
      cp)
        case "$2" in
          current-image:/webui/.) cp -R "$image_fixture/webui/." "$3" ;;
          current-image:/usr/local/*) cp "$image_fixture/${2#current-image:/usr/local/}" "$3" ;;
          *) fail "unexpected image copy: $2" ;;
        esac
        ;;
      buildx)
        case "$4" in
          bot@*) runtime_image_json bot ;;
          webui@*) runtime_image_json webui ;;
          *) fail "unexpected runtime configuration reference: $4" ;;
        esac
        ;;
      *) fail "unexpected current-layout verifier command: $*" ;;
    esac
  }
  assert_image_verification_fails() {
    local component="$1" reason="$2" output
    if output="$(TMPDIR="$verify_fixture" verify_published_image \
      "$component" "$component" "$MOCK_BUILD_DIGEST" "$context" current 2>&1)"; then
      fail "image verification accepted $component despite $reason"
    fi
    grep -Fxq "Image publication failed: $reason" <<<"$output" \
      || fail "unexpected image verification output: $output"
  }

  write_image_inventory
  TMPDIR="$verify_fixture" verify_published_image bot bot "$MOCK_BUILD_DIGEST" "$context" current
  TMPDIR="$verify_fixture" verify_published_image webui webui "$MOCK_BUILD_DIGEST" "$context" current

  printf 'different service executable\n' >"$image_fixture/bin/jmodguard-bot"
  assert_image_verification_fails bot 'effective service binaries do not match image inventory'

  : >"$image_fixture/bin/jmodguard-bot"
  write_image_inventory
  assert_image_verification_fails bot 'published service executable is empty'

  printf '<p>Changed WebUI</p>\n' >"$image_fixture/webui/index.html"
  assert_image_verification_fails webui 'published WebUI files differ from the packaged assets'
)

reload_publisher
EARLY_SIGNING_DIR="$(mktemp -d "${TMPDIR:-/tmp}/early-signing-XXXXXX")"
umask 077
printf '%s' "$SIGNING_KEY_VALUE" >"$EARLY_SIGNING_DIR/key"
printf '%s' "$SIGNING_PASSWORD_VALUE" >"$EARLY_SIGNING_DIR/password"
export JMODGUARD_SIGNING_SECRETS_DIR="$EARLY_SIGNING_DIR"
JMODGUARD_UPDATE_SIGNING_KEY="$SIGNING_KEY_VALUE"
JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD_VALUE"
if exercise_publish 1 >/dev/null 2>&1; then
  fail 'pre-staged signing secrets on disk must fail before image build'
fi
printf '%s\n' "${PUBLISH_LAST_ERROR:-}" | grep -q 'staged on disk' \
  || fail 'pre-staged signing secrets must fail with a staged-on-disk error'
rm -rf "$EARLY_SIGNING_DIR"
unset JMODGUARD_SIGNING_SECRETS_DIR

# Exercise the production queue with a file-backed Docker fixture so the
# parent can observe registry writes after the promotion shell exits.
promotion_image=ghcr.io/jatmn/jmodguard-bot
candidate_digest="sha256:$(printf 'b%.0s' {1..64})"
previous_digest="sha256:$(printf 'a%.0s' {1..64})"
concurrent_digest="sha256:$(printf 'c%.0s' {1..64})"
for promotion_case in create-failure digest-mismatch inspect-failure interrupted concurrent-change; do
  registry_dir="$PUBLISH_TEST_TRACE_DIR/promotion-$promotion_case"
  mkdir "$registry_dir"
  printf '%s\n' "$previous_digest" >"$registry_dir/$HEAD_SHA"
  printf '%s\n' "$previous_digest" >"$registry_dir/latest"
  : >"$registry_dir/writes"

  set +e
  promotion_output="$(
    exec 2>&1
    reload_publisher
    docker() {
      local ref tag digest
      case "$*" in
        "buildx imagetools inspect $promotion_image:"*" --format {{json .Manifest}}")
          tag="${4##*:}"
          if [[ "$promotion_case" == inspect-failure && "$tag" == latest ]]; then
            echo 'registry: connection refused' >&2
            return 1
          fi
          printf '{"digest":"%s","size":10}\n' "$(<"$registry_dir/$tag")"
          ;;
        "buildx imagetools create --prefer-index=false --tag $promotion_image:"*" $promotion_image@"*)
          ref="$6"
          tag="${ref##*:}"
          digest="${7#*@}"
          printf '%s %s\n' "$tag" "$digest" >>"$registry_dir/writes"
          if [[ "$tag" == latest && "$digest" == "$candidate_digest" ]]; then
            case "$promotion_case" in
              create-failure)
                # An error response can follow a registry write.
                printf '%s\n' "$digest" >"$registry_dir/$tag"
                return 1 ;;
              digest-mismatch) return 0 ;; # Accepted, but the tag still points at the old digest.
              concurrent-change)
                printf '%s\n' "$concurrent_digest" >"$registry_dir/$HEAD_SHA"
                return 1 ;;
            esac
          fi
          printf '%s\n' "$digest" >"$registry_dir/$tag"
          if [[ "$promotion_case" == interrupted && "$tag" == latest && "$digest" == "$candidate_digest" ]]; then
            kill -TERM "$BASHPID"
          fi
          ;;
        *) fail "unexpected docker command during promotion: $*" ;;
      esac
    }
    gh() { fail "unexpected GitHub request during promotion: $*"; }

    resolve_promotion_target "$promotion_image" "$HEAD_SHA" "$candidate_digest"
    resolve_promotion_target "$promotion_image" latest "$candidate_digest"
    commit_queued_promotions
  )"
  promotion_status=$?
  set -e

  expected_status=1
  expected_error="failed to promote $promotion_image:latest"
  expected_sha_digest="$previous_digest"
  expected_writes="$(printf '%s %s\n' "$HEAD_SHA" "$candidate_digest" latest "$candidate_digest")"
  restore_sha="$HEAD_SHA $previous_digest"
  if [[ "$promotion_case" == interrupted ]]; then
    expected_status=143
    expected_error=""
  fi
  case "$promotion_case" in
    create-failure|interrupted)
      expected_writes+=$'\n'"latest $previous_digest"$'\n'"$restore_sha" ;;
    digest-mismatch)
      expected_writes+=$'\n'"$restore_sha" ;;
    inspect-failure)
      expected_error="cannot inspect $promotion_image:latest before promotion"
      expected_writes="" ;;
    concurrent-change)
      expected_error="rollback skipped $promotion_image:$HEAD_SHA: changed since promotion"
      expected_sha_digest="$concurrent_digest" ;;
  esac
  [[ "$promotion_status" == "$expected_status" ]] \
    || fail "$promotion_case: expected exit $expected_status, got $promotion_status: $promotion_output"
  [[ "$(<"$registry_dir/$HEAD_SHA")" == "$expected_sha_digest" ]] \
    || fail "$promotion_case: source SHA tag did not retain the expected digest"
  [[ "$(<"$registry_dir/latest")" == "$previous_digest" ]] \
    || fail "$promotion_case: latest did not retain its previous digest"
  [[ "$(<"$registry_dir/writes")" == "$expected_writes" ]] \
    || fail "$promotion_case: expected writes [$expected_writes], got [$(<"$registry_dir/writes")]"
  [[ "$promotion_output" == *"$expected_error"* ]] \
    || fail "$promotion_case: expected '$expected_error', got: $promotion_output"
done

# Early registry-delete failures must explain which prerequisite failed.
reload_publisher
for delete_case in invalid-ref missing-token list-failure malformed-list invalid-id; do
  if delete_output="$(
    GHCR_TOKEN=fixture
    delete_ref="ghcr.io/jatmn/jmodguard-bot:latest"
    case "$delete_case" in
      invalid-ref) delete_ref=invalid ;;
      missing-token) unset GHCR_TOKEN GITHUB_TOKEN ;;
      list-failure) registry_fetch_versions() { return 1; } ;;
      malformed-list)
        registry_fetch_versions() {
          printf '[{"metadata":{"container":{"tags":1}}}]'
        }
        ;;
      invalid-id)
        registry_fetch_versions() {
          printf '[{"id":"1invalid","metadata":{"container":{"tags":["latest"]}}}]'
        }
        ;;
    esac
    registry_delete_tag "$delete_ref" 2>&1
  )"; then
    fail "registry delete accepted $delete_case"
  fi
  case "$delete_case" in
    invalid-ref) expected_error='invalid image tag reference' ;;
    missing-token) expected_error='requires GHCR_TOKEN or GITHUB_TOKEN' ;;
    list-failure) expected_error='package version list failed' ;;
    malformed-list) expected_error='package version match was unreadable' ;;
    invalid-id) expected_error='package version ID was invalid' ;;
  esac
  [[ "$delete_output" == *"$expected_error"* ]] \
    || fail "registry delete did not explain $delete_case: $delete_output"
done

# Exercise both DELETE branches with transient and exhausted registry failures.
for delete_mode in direct detached; do
  for delete_failures in 1 3; do
    (
      reload_publisher
      DELETE_CALLS=0
      MOVED=0
      RESTORED=0
      GHCR_TOKEN=fixture-token
      DELETE_TAG="${HEAD_SHA}"
      DELETE_DIGEST="sha256:$(printf 'd%.0s' {1..64})"
      registry_fetch_versions() {
        if [[ "$delete_mode" == direct ]]; then
          printf '[{"id":11,"metadata":{"container":{"tags":["%s"]}}}]' "$DELETE_TAG"
        elif [[ "$MOVED" == 0 ]]; then
          printf '[{"id":21,"name":"%s","metadata":{"container":{"tags":["kept","%s"]}}}]' "$DELETE_DIGEST" "$DELETE_TAG"
        else
          printf '[{"id":21,"name":"%s","metadata":{"container":{"tags":["kept"]}}},{"id":99,"metadata":{"container":{"tags":["%s"]}}}]' "$DELETE_DIGEST" "$DELETE_TAG"
        fi
      }
      gh() {
        local expected=11
        [[ "$delete_mode" == direct ]] || expected=99
        [[ "$*" == "api --method DELETE /users/jatmn/packages/container/jmodguard-bot/versions/${expected}" ]] \
          || fail "unexpected DELETE: $*"
        DELETE_CALLS=$((DELETE_CALLS + 1))
        [[ "$DELETE_CALLS" -gt "$delete_failures" ]]
      }
      docker() {
        case "$1 $2 $3" in
          'buildx build --builder') MOVED=1 ;;
          'buildx imagetools create')
            [[ "$DELETE_CALLS" == 3 ]] || fail 'restore must follow all DELETE attempts'
            [[ "$*" == "buildx imagetools create --prefer-index=false --tag ghcr.io/jatmn/jmodguard-bot:${DELETE_TAG} ghcr.io/jatmn/jmodguard-bot@${DELETE_DIGEST}" ]] \
              || fail "unexpected restore: $*"
            RESTORED=1 ;;
          *) fail "unexpected docker: $*" ;;
        esac
      }
      sleep() { :; }
      delete_status=0
      registry_delete_tag "ghcr.io/jatmn/jmodguard-bot:${DELETE_TAG}" || delete_status=$?
      if [[ "$delete_failures" == 1 ]]; then
        assert_eq "$delete_status" 0
        assert_eq "$DELETE_CALLS" 2
        assert_eq "$RESTORED" 0
      else
        [[ "$delete_status" -ne 0 ]] || fail 'exhausted DELETE retries must fail'
        assert_eq "$DELETE_CALLS" 3
        if [[ "$delete_mode" == detached ]]; then
          assert_eq "$RESTORED" 1
        else
          assert_eq "$MOVED" 0
          assert_eq "$RESTORED" 0
        fi
      fi
    )
  done
done

# Promote abort must report imagetools restore and registry delete failures.
reload_publisher
unset -f docker
ABORT_RESTORE_TAG="ghcr.io/jatmn/jmodguard-api:${HEAD_SHA}"
ABORT_DELETE_TAG="ghcr.io/jatmn/jmodguard-api:latest"
ABORT_PREV="sha256:$(printf 'd%.0s' {1..64})"
docker() {
  if [[ "$1 $2 $3" == 'buildx imagetools create' ]]; then
    echo 'imagetools: restore write failed' >&2
    return 1
  fi
  echo "unexpected docker $*" >&2
  return 1
}
inspect_digest() { printf '%s\t10\n' "$MOCK_BUILD_DIGEST"; }
for abort_case in missing-token registry-io; do
  ABORT_SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/promote-abort-scratch-XXXXXX")"
  PROMOTION_ROLLBACK=("${ABORT_DELETE_TAG}||${MOCK_BUILD_DIGEST}" "${ABORT_RESTORE_TAG}|${ABORT_PREV}|${MOCK_BUILD_DIGEST}")
  PROMOTION_SCRATCHES=("$ABORT_SCRATCH")
  set +e
  abort_output="$(
    if [[ "$abort_case" == missing-token ]]; then
      unset GHCR_TOKEN GITHUB_TOKEN
    else
      GHCR_TOKEN=fixture
      registry_fetch_versions() {
        printf '[{"id":1,"metadata":{"container":{"tags":["latest"]}}}]'
      }
      gh() {
        [[ "$1 $2 $3" == 'api --method DELETE' ]] || fail "unexpected gh $*"
        echo 'registry: delete request failed' >&2
        return 1
      }
    fi
    abort_promotion "$ABORT_RESTORE_TAG" 2>&1
  )"
  abort_status=$?
  set -e
  [[ "$abort_status" -ne 0 ]] || fail 'promote abort must fail when rollback I/O fails'
  printf '%s\n' "$abort_output" | grep -q 'imagetools: restore write failed' \
    || fail "promote abort swallowed the imagetools restore error: $abort_output"
  printf '%s\n' "$abort_output" | grep -q "rollback failed to restore ${ABORT_RESTORE_TAG} to ${ABORT_PREV}" \
    || fail "promote abort must name the tag whose imagetools restore failed: $abort_output"
  printf '%s\n' "$abort_output" | grep -q "rollback failed to delete ${ABORT_DELETE_TAG}" \
    || fail "promote abort must name the tag whose registry delete failed: $abort_output"
  printf '%s\n' "$abort_output" | grep -q 'command not found' \
    && fail "registry delete must use the production helper: $abort_output"
  printf '%s\n' "$abort_output" | grep -q "failed to promote ${ABORT_RESTORE_TAG}; rollback failed" \
    || fail "promote abort must report the rollback failure: $abort_output"
  [[ ! -d "$ABORT_SCRATCH" ]] || fail 'promote abort must remove promotion scratch when rollback I/O fails'
  if [[ "$abort_case" == missing-token ]]; then
    [[ "$abort_output" == *'requires GHCR_TOKEN or GITHUB_TOKEN'* ]] \
      || fail "registry delete must explain missing credentials: $abort_output"
  else
    [[ "$abort_output" == *'registry: delete request failed'* ]] \
      || fail "promote abort swallowed the registry I/O error: $abort_output"
  fi
done
unset -f docker

reload_publisher
SIGNING_PUBLIC_KEY="$TEST_SIGNING_PUBLIC_KEY"
export SIGNING_PUBLIC_KEY
signature_skip_image='ghcr.io/jatmn/jmodguard-api'
signature_digest_trace="$PUBLISH_TEST_TRACE_DIR/signature-digest.log"
inspect_digest() {
  printf '%s\n' "$1" >>"$signature_digest_trace"
  [[ "$1" == "${signature_skip_image}:latest" ]] && printf '%s\t' "$MOCK_BUILD_DIGEST"
}
# Keep both fixtures far from the current clock while using the real expiry calculation.
signature_published_at='9000-01-01T00:00:00Z'
image_published_at() { printf '%s' "$signature_published_at"; }
verify_args="$PUBLISH_TEST_TRACE_DIR/signature-verify.args"
expected_verify_args="$PUBLISH_TEST_TRACE_DIR/expected-signature-verify.args"
printf '%s\0' verify --key "$TEST_SIGNING_PUBLIC_KEY" "${signature_skip_image}@${MOCK_BUILD_DIGEST}" >"$expected_verify_args"
cosign_verify_status=1
cosign() {
  printf '%s\0' "$@" >>"$verify_args"
  return "$cosign_verify_status"
}
: >"$verify_args"
published_signature_still_valid "$signature_skip_image" \
  && fail 'rejected signature must prevent the unchanged-image skip'
cmp -s "$verify_args" "$expected_verify_args" \
  || fail 'rejected verification must receive verify, --key, the key path, and the image digest as separate arguments'
cosign_verify_status=0
: >"$verify_args"
published_signature_still_valid "$signature_skip_image" \
  || fail 'a verified unexpired signature must allow the unchanged-image skip'
cmp -s "$verify_args" "$expected_verify_args" \
  || fail 'successful verification must receive verify, --key, the key path, and the image digest as separate arguments'
signature_published_at='2000-01-01T00:00:00Z'
: >"$verify_args"
if published_signature_still_valid "$signature_skip_image"; then
  fail 'a verified but expired signature must prevent the unchanged-image skip'
fi
cmp -s "$verify_args" "$expected_verify_args" \
  || fail 'expired signature must reach verification for the expected image digest'
unset -f cosign
missing_cosign_path="$(mktemp -d "${TMPDIR:-/tmp}/publish-no-cosign-XXXXXX")"
ln -s "$(type -P cut)" "$missing_cosign_path/cut"
: >"$signature_digest_trace"
if (
  PATH="$missing_cosign_path"
  published_signature_still_valid "$signature_skip_image"
); then
  fail 'missing cosign must fail closed instead of skipping signature revalidation'
fi
[[ ! -s "$signature_digest_trace" ]] || fail 'missing cosign must refuse before inspecting the image'
rm -rf "$missing_cosign_path"

# Parallel signing runs bot, api, and webui concurrently, merges deferred queues
# in deterministic component order, and promotes nothing when any component fails.
(
  reload_publisher
  parallel_tmp="$(mktemp -d "${TMPDIR:-/tmp}/publish-parallel-sign-XXXXXX")"
  trap 'rm -rf "$parallel_tmp"' EXIT
  state_base="$parallel_tmp/states"
  barrier_dir="$parallel_tmp/barrier"
  trace_dir="$parallel_tmp/traces"
  scratch_parent="$parallel_tmp/scratch"
  mkdir -p "$state_base" "$barrier_dir" "$trace_dir" "$scratch_parent"
  for component in bot api webui; do
    mkdir -p "$state_base/publish-state-${component}"
    JMODGUARD_PUBLISH_STATE_DIR="$state_base/publish-state-${component}" \
      write_publish_handoff "$component" true "$MOCK_BUILD_DIGEST"
    JMODGUARD_PUBLISH_STATE_DIR="$state_base/publish-state-${component}" \
      write_publish_state "$component" "$(COMPONENT="$component" IMAGE="ghcr.io/jatmn/jmodguard-${component}" SHA="$HEAD_SHA" LABEL="" MODE=main CHANNEL="" DIGEST="$MOCK_BUILD_DIGEST" STAGING_REF="$(staging_ref "$component")" node --input-type=commonjs - <<'JS'
process.stdout.write(JSON.stringify({
  component: process.env.COMPONENT,
  image: process.env.IMAGE,
  sha: process.env.SHA,
  label: process.env.LABEL,
  mode: process.env.MODE,
  channel: process.env.CHANNEL,
  published_digest: process.env.DIGEST,
  staging_ref: process.env.STAGING_REF,
}));
JS
)"
  done

  with_main
  GHCR_USERNAME=publisher
  GHCR_TOKEN=test-secret
  GITHUB_TOKEN=""
  JMODGUARD_PUBLISH_PHASE=sign
  JMODGUARD_DEFER_PROMOTION=1
  PLAN_JSON="$(plan_json main "" "$HEAD_SHA" "$HEAD_SHA" "")"
  JMODGUARD_UPDATE_SIGNING_KEY="$SIGNING_KEY_VALUE"
  JMODGUARD_UPDATE_SIGNING_PASSWORD="$SIGNING_PASSWORD_VALUE"
  TMPDIR="$scratch_parent"
  export GHCR_USERNAME GHCR_TOKEN GITHUB_TOKEN JMODGUARD_PUBLISH_PHASE JMODGUARD_DEFER_PROMOTION \
    PLAN_JSON JMODGUARD_UPDATE_SIGNING_KEY JMODGUARD_UPDATE_SIGNING_PASSWORD TMPDIR

  run_git() {
    case "$1" in
      rev-parse) printf '%s\n' "$HEAD_SHA" ;;
      status) printf '' ;;
      *) fail "unexpected git $*" ;;
    esac
  }
  read_publication_plan() { printf '%s\n' "$PLAN_JSON"; }
  redact_tokens() { :; }
  run_docker() {
    [[ "$1" != --deadline ]] || shift 2
    if [[ "$1" == login ]]; then
      cat >/dev/null
      [[ -n "${DOCKER_CONFIG:-}" && -d "$DOCKER_CONFIG" ]] || fail 'docker login requires isolated DOCKER_CONFIG'
      printf '%s\n' "$DOCKER_CONFIG" >>"$trace_dir/docker-configs"
      return 0
    fi
    if [[ "$1 $2" == 'buildx imagetools' ]]; then
      if [[ "$*" == *'{{json .Image}}'* ]]; then
        printf '%s' '{"config":{"Labels":{"io.jmodguard.published-at":"2026-10-27T12:00:00Z","org.opencontainers.image.revision":"abc"}}}'
        return 0
      fi
      printf '{"digest":"%s","size":10}\n' "$MOCK_BUILD_DIGEST"
      return 0
    fi
    return 0
  }
  registry_promote_tag() {
    printf 'promote %s\n' "$*" >>"$trace_dir/promotions"
    return 0
  }
  sign_published_digest() {
    local component="$1"
    [[ -n "${TUF_ROOT:-}" && -d "$TUF_ROOT" ]] || publish_fail "${component}: parallel signing requires isolated TUF_ROOT"
    printf '%s\n' "$TUF_ROOT" >>"$trace_dir/tuf-roots"
    printf '%s\n' "$component" >"$barrier_dir/${component}.entered"
    # Release only once all three workers are simultaneously inside signing.
    local waited=0
    while [[ ! ( -f "$barrier_dir/bot.entered" && -f "$barrier_dir/api.entered" && -f "$barrier_dir/webui.entered" ) ]]; do
      (( waited < 50 )) || publish_fail "${component}: parallel signing barrier timed out"
      waited=$((waited + 1))
      sleep 0.05
    done
    printf 'signed %s\n' "$component" >>"$trace_dir/signed"
    return 0
  }

  output="$(
    sign_components_parallel "$state_base" bot api webui
    finish_deferred_promotions
  )" || fail "parallel signing and promotion failed: $output"
  assert_eq "$(wc -l <"$trace_dir/signed")" 3
  assert_eq "$(sort -u "$trace_dir/docker-configs" | wc -l)" 4
  assert_eq "$(sort -u "$trace_dir/tuf-roots" | wc -l)" 3
  expected_promotions="$(printf '%s\n' \
    "promote --prefer-index=false --tag ghcr.io/jatmn/jmodguard-bot:${HEAD_SHA} ghcr.io/jatmn/jmodguard-bot@${MOCK_BUILD_DIGEST}" \
    "promote --prefer-index=false --tag ghcr.io/jatmn/jmodguard-bot:latest ghcr.io/jatmn/jmodguard-bot@${MOCK_BUILD_DIGEST}" \
    "promote --prefer-index=false --tag ghcr.io/jatmn/jmodguard-api:${HEAD_SHA} ghcr.io/jatmn/jmodguard-api@${MOCK_BUILD_DIGEST}" \
    "promote --prefer-index=false --tag ghcr.io/jatmn/jmodguard-api:latest ghcr.io/jatmn/jmodguard-api@${MOCK_BUILD_DIGEST}" \
    "promote --prefer-index=false --tag ghcr.io/jatmn/jmodguard-webui:${HEAD_SHA} ghcr.io/jatmn/jmodguard-webui@${MOCK_BUILD_DIGEST}" \
    "promote --prefer-index=false --tag ghcr.io/jatmn/jmodguard-webui:latest ghcr.io/jatmn/jmodguard-webui@${MOCK_BUILD_DIGEST}")"
  assert_eq "$(<"$trace_dir/promotions")" "$expected_promotions"
  for component in bot api webui; do
    [[ ! -e "$state_base/publish-state-${component}/${component}.json" ]] \
      || fail "parallel promotion did not clear build state for ${component}"
  done
  [[ -z "$(ls -A "$scratch_parent" 2>/dev/null || true)" ]] \
    || fail "parallel signing left scratch behind: $(ls -A "$scratch_parent")"

  # If any worker fails signing, no component may be promoted and state stays intact.
  rm -f "$trace_dir/promotions" "$trace_dir/signed" "$trace_dir/docker-configs"
  for component in bot api webui; do
    JMODGUARD_PUBLISH_STATE_DIR="$state_base/publish-state-${component}" \
      write_publish_state "$component" "$(COMPONENT="$component" IMAGE="ghcr.io/jatmn/jmodguard-${component}" SHA="$HEAD_SHA" LABEL="" MODE=main CHANNEL="" DIGEST="$MOCK_BUILD_DIGEST" STAGING_REF="$(staging_ref "$component")" node --input-type=commonjs - <<'JS'
process.stdout.write(JSON.stringify({
  component: process.env.COMPONENT,
  image: process.env.IMAGE,
  sha: process.env.SHA,
  label: process.env.LABEL,
  mode: process.env.MODE,
  channel: process.env.CHANNEL,
  published_digest: process.env.DIGEST,
  staging_ref: process.env.STAGING_REF,
}));
JS
)"
  done
  sign_published_digest() {
    local component="$1"
    printf 'signed %s\n' "$component" >>"$trace_dir/signed"
    [[ "$component" != api ]] || return 1
  }
  if (
    sign_components_parallel "$state_base" bot api webui
    finish_deferred_promotions
  ) >/dev/null 2>&1; then
    fail 'parallel signing must fail when any component fails'
  fi
  [[ ! -s "$trace_dir/promotions" ]] || fail 'failed parallel signing must not promote any tag'
  for component in bot api webui; do
    [[ -s "$state_base/publish-state-${component}/${component}.json" ]] \
      || fail "failed parallel signing must retain build state for ${component}"
  done
  [[ -z "$(ls -A "$scratch_parent" 2>/dev/null || true)" ]] \
    || fail "failed parallel signing left scratch behind: $(ls -A "$scratch_parent")"

  # Skipped components must not block active components or log in unnecessarily.
  rm -f "$trace_dir/promotions" "$trace_dir/signed" "$trace_dir/docker-configs"
  for component in bot api webui; do
    rm -f "$state_base/publish-state-${component}/${component}.json"
    JMODGUARD_PUBLISH_STATE_DIR="$state_base/publish-state-${component}" \
      write_publish_handoff "$component" false
  done
  skip_output="$(
    sign_components_parallel "$state_base" bot api webui
    finish_deferred_promotions
  )" || fail "all-skip parallel signing must succeed: $skip_output"
  [[ ! -s "$trace_dir/promotions" ]] || fail 'all-skip parallel signing must not promote tags'
  [[ ! -s "$trace_dir/docker-configs" ]] || fail 'all-skip parallel signing must not log in to registry'
)

cleanup_test_signing
trap - EXIT
eval "${TEST_SIGNING_TRAP#trap -- }" 2>/dev/null || true

echo 'publish-image-test: ok'
