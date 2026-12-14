#!/usr/bin/env bash
# Check the environment passed to Dylint without installing its toolchain.
# shellcheck disable=SC2030,SC2031
set -euo pipefail
# The rustup stub auto-installs unless RUSTUP_AUTO_INSTALL=0. Only dylint.sh
# may set it, or an inherited value would hide a check that auto-installs.
unset RUSTUP_AUTO_INSTALL

root="$(git rev-parse --show-toplevel)"
fixture="$(mktemp -d "${TMPDIR:-/tmp}/jmodguard-dylint-test.XXXXXX")"
trap 'rm -rf "$fixture"' EXIT
mkdir -p "$fixture/project/scripts" "$fixture/project/tools/dylint/test-flake" "$fixture/bin" "$fixture/external"
cat >"$fixture/bin/node" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
[[ "$1" == scripts/check-test-flakes.mjs && -s "$3" ]]
shift
case "$1" in
  rust) [[ "$#" -ge 3 ]]; cat >/dev/null ;;
  rust-fixture) [[ "$#" -eq 2 ]] ;;
  *) exit 1 ;;
esac
if [ -n "${DYLINT_TEST_PHASE_LOG:-}" ]; then
  printf '%s\n' "$1" >>"$DYLINT_TEST_PHASE_LOG"
fi
SH
chmod +x "$fixture/bin/node"
git init -q "$fixture/project"
cp "$root/scripts/dylint.sh" "$fixture/project/scripts/dylint.sh"
cat > "$fixture/project/dylint.toml" <<'EOF'
[[workspace.metadata.dylint.libraries]]
tag = "v6.4.0"
EOF

fail() {
  echo "dylint test: $*" >&2
  exit 1
}

# Every stub logs the git config entries it inherits, so a test can tell
# which commands saw an entry.
cat > "$fixture/record-git-config.sh" <<'SH'
if [ -n "${DYLINT_TEST_GIT_CONFIG_LOG:-}" ]; then
  {
    printf '%s %s:' "${0##*/}" "$*"
    env | awk '/^GIT_CONFIG_/' | sort | tr '\n' ' '
    echo
  } >>"$DYLINT_TEST_GIT_CONFIG_LOG"
fi
SH

cat > "$fixture/bin/cargo" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=/dev/null
[ -z "${DYLINT_TEST_RECORDER:-}" ] || source "$DYLINT_TEST_RECORDER"
field() {
  local name="$1"
  if [ -n "${!name+x}" ]; then
    printf '%s=%s\n' "$name" "${!name}"
  else
    printf '%s=unset\n' "$name"
  fi
}
if [ "${1:-}" = install ] && [ "${2:-}" = --list ]; then
  if [ "${3:-}" = --root ]; then
    ver="${DYLINT_TEST_ROOT_VERSION:-6.4.0}"
  else
    ver="${DYLINT_TEST_LISTED_VERSION:-6.4.0}"
  fi
  printf 'cargo-dylint v%s:\n    cargo-dylint\n\ndylint-link v%s:\n    dylint-link\n' "$ver" "$ver"
  if [ -n "${DYLINT_TEST_LARGE_CARGO_LIST:-}" ]; then
    cat "$DYLINT_TEST_LARGE_CARGO_LIST"
  fi
elif [ "${1:-}" = install ]; then
  {
    field RUSTFLAGS
    field CARGO_ENCODED_RUSTFLAGS
    printf 'argv=%s\n' "$*"
  } > "$DYLINT_TEST_INSTALL_CAPTURE"
elif [ "${1:-}" = '+nightly-2026-08-20' ] && [ "${2:-}" = build ]; then
  [ "$*" = '+nightly-2026-08-20 build --locked' ]
  mkdir -p "$CARGO_TARGET_DIR/debug"
  printf 'x' >"$CARGO_TARGET_DIR/debug/libtest_flake@nightly-2026-08-20-x86_64-unknown-linux-gnu.so"
elif [ "${1:-}" = dylint ]; then
  if [ "${2:-}" = --help ]; then
    if [ "${DYLINT_TEST_HELP_NO_METADATA:-1}" = 0 ]; then
      printf '%s\n' '--all'
    else
      printf '%s\n' '--no-metadata'
    fi
    exit 0
  fi
  if [ -n "${DYLINT_TEST_PHASE_LOG:-}" ]; then
    printf '%s\n' cargo-dylint >>"$DYLINT_TEST_PHASE_LOG"
  fi
  {
    field TMPDIR
    field CARGO_HOME
    field RUSTFLAGS
    field CARGO_ENCODED_RUSTFLAGS
    field DYLINT_RUSTFLAGS
    field CARGO_TARGET_DIR
    field PATH
    for name in GIT_CONFIG_COUNT GIT_CONFIG_KEY_0 GIT_CONFIG_VALUE_0 GIT_CONFIG_KEY_1 GIT_CONFIG_VALUE_1 GIT_CONFIG_KEY_2; do
      field "$name"
    done
    printf 'argv=%s\n' "$*"
  } > "$DYLINT_TEST_CAPTURE"
  exit "${DYLINT_TEST_LINT_RC:-0}"
else
  echo "dylint test cargo: unexpected invocation: $*" >&2
  exit 1
fi
SH
chmod +x "$fixture/bin/cargo"

cat > "$fixture/bin/git" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=/dev/null
[ -z "${DYLINT_TEST_RECORDER:-}" ] || source "$DYLINT_TEST_RECORDER"
if [ "${1:-}" = ls-remote ]; then
  printf '%s refs/tags/v6.4.0\n' '703f588db3e50ca3519bc9abea2eac2a9308a70d'
  exit 0
fi
exec /usr/bin/git "$@"
SH
chmod +x "$fixture/bin/git"

cat > "$fixture/bin/curl" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=/dev/null
[ -z "${DYLINT_TEST_RECORDER:-}" ] || source "$DYLINT_TEST_RECORDER"
if [ "${DYLINT_TEST_CURL_FAIL:-0}" = 1 ]; then
  echo "dylint test curl: network down" >&2
  exit 1
fi
printf '%s\n' '[toolchain]' 'channel = "nightly-2026-08-20"' 'components = ["llvm-tools-preview", "rustc-dev"]'
SH
chmod +x "$fixture/bin/curl"

cat > "$fixture/bin/rustc" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=/dev/null
[ -z "${DYLINT_TEST_RECORDER:-}" ] || source "$DYLINT_TEST_RECORDER"
if [ -n "${DYLINT_TEST_TOOLCHAIN_STATE:-}" ] && [ ! -f "$DYLINT_TEST_TOOLCHAIN_STATE" ]; then
  echo 'dylint test rustc: toolchain is not installed (auto-install disabled)' >&2
  exit 1
fi
if [ "${1:-}" = '+nightly-2026-08-20' ] && [ "${2:-}" = -vV ]; then
  [ "${DYLINT_TEST_RUSTC_FAIL:-0}" != 1 ] || exit 1
  printf '%s\n' 'commit-hash: abcdefabcdefabcdefabcdefabcdefabcdefabcd' 'host: x86_64-unknown-linux-gnu'
  exit 0
fi
if [ "$*" = '+nightly-2026-08-20 --print host-tuple' ]; then
  printf '%s\n' 'x86_64-unknown-linux-gnu'
  exit 0
fi
echo "dylint test rustc: unexpected invocation: $*" >&2
exit 1
SH
chmod +x "$fixture/bin/rustc"

cat > "$fixture/bin/rustup" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=/dev/null
[ -z "${DYLINT_TEST_RECORDER:-}" ] || source "$DYLINT_TEST_RECORDER"
case "$*" in
  'component list --toolchain nightly-2026-08-20')
    state="${DYLINT_TEST_TOOLCHAIN_STATE:-}"
    # Like rustup, auto-install a missing toolchain without the requested
    # components unless RUSTUP_AUTO_INSTALL=0 disables it.
    if [ -n "$state" ] && [ ! -f "$state" ] && [ "${RUSTUP_AUTO_INSTALL:-1}" != 0 ]; then
      echo 'warn: the missing active toolchain has been auto-installed' >&2
      echo auto-installed >"$state"
      exit 0
    fi
    [ -n "$state" ] && [ -f "$state" ] || exit 1
    if [ "${DYLINT_TEST_PARTIAL_COMPONENTS:-0}" = 1 ]; then
      printf '%s\n' 'llvm-tools-x86_64-unknown-linux-gnu (installed)'
      exit 0
    fi
    printf '%s\n' 'llvm-tools-x86_64-unknown-linux-gnu (installed)' 'rustc-dev-x86_64-unknown-linux-gnu (installed)'
    if [ -n "${DYLINT_TEST_LARGE_COMPONENT_LIST:-}" ]; then
      cat "$DYLINT_TEST_LARGE_COMPONENT_LIST"
    fi
    ;;
  'toolchain install nightly-2026-08-20 --profile minimal --component llvm-tools-preview,rustc-dev')
    if [ "${DYLINT_TEST_RUSTUP_FAIL:-0}" = 1 ]; then
      echo 'dylint test rustup: install failed' >&2
      exit 1
    fi
    echo installed >>"${DYLINT_TEST_TOOLCHAIN_STATE:?}"
    ;;
  *) echo "dylint test rustup: unexpected invocation: $*" >&2; exit 1 ;;
esac
SH
chmod +x "$fixture/bin/rustup"
touch "$fixture/toolchain-ready"

capture="$fixture/capture"
install_capture="$fixture/install-capture"
stdout_file="$fixture/stdout"
git_config_log="$fixture/git-config-log"

value() {
  local file="$1" key="$2" line
  while IFS= read -r line; do
    case "$line" in
      "$key="*) printf '%s\n' "${line#"$key="}"; return 0 ;;
    esac
  done < "$file"
  fail "missing $key"
}

expect() {
  local file="$1" key="$2" expected="$3" actual
  actual="$(value "$file" "$key")"
  if [ "$actual" != "$expected" ]; then
    fail "$key expected [$expected] got [$actual]"
  fi
}

expected_local_lib="$fixture/project/target-dylint/dylint/test-flake/debug/libtest_flake@nightly-2026-08-20-x86_64-unknown-linux-gnu.so"
metadata_args="dylint --all --fail-on-no-libraries --lib-path $expected_local_lib -- --locked --all-targets --message-format=json"

run_dylint() {
  local tmpdir="$1"
  shift
  (
    cd "$fixture/project"
    JMODGUARD_CI_PREFIX="$fixture/opt" \
    PATH="$fixture/bin:$PATH" \
      DYLINT_TEST_CAPTURE="$capture" \
      DYLINT_TEST_INSTALL_CAPTURE="$install_capture" \
      DYLINT_TEST_TOOLCHAIN_STATE="${DYLINT_TEST_TOOLCHAIN_STATE:-$fixture/toolchain-ready}" \
      DYLINT_TEST_RECORDER="$fixture/record-git-config.sh" \
      DYLINT_TEST_GIT_CONFIG_LOG="$git_config_log" \
      TMPDIR="$tmpdir" \
      env -u CARGO_TARGET_DIR -u JMODGUARD_DYLINT_PACKAGES -u DYLINT_CARGO_HOME \
        -u GIT_CONFIG_COUNT -u GIT_CONFIG_KEY_0 -u GIT_CONFIG_VALUE_0 \
        "$@" bash scripts/dylint.sh >"$stdout_file" 2>&1
  )
}

inside="$fixture/project/.tmp/dylint"
run_dylint "$inside" \
  RUSTFLAGS='-C debuginfo=0' CARGO_ENCODED_RUSTFLAGS='-D warnings'
actual_tmp="$(value "$capture" TMPDIR)"
case "$actual_tmp/" in
  "$fixture/project/"*) fail "temporary project stayed inside workspace: $actual_tmp" ;;
esac
expect "$capture" TMPDIR /tmp
expect "$capture" CARGO_HOME "$inside/cargo-home"
expect "$capture" RUSTFLAGS unset
expect "$capture" CARGO_ENCODED_RUSTFLAGS unset
expect "$capture" DYLINT_RUSTFLAGS '-C debuginfo=0 -D warnings -F scalar_clip -F untyped_web_json --force-warn=test_flake'
expect "$capture" CARGO_TARGET_DIR target-dylint

run_dylint "$fixture/external" \
  RUSTFLAGS='-C debuginfo=0' CARGO_ENCODED_RUSTFLAGS='-D warnings'
expect "$capture" TMPDIR "$fixture/external"
expect "$capture" CARGO_HOME "$fixture/external/cargo-home"

# Both Node checks succeed; the lint producer must still fail the pipeline.
lint_rc=0
phase_log="$fixture/phases"
run_dylint "$fixture/external" DYLINT_TEST_LINT_RC=1 DYLINT_TEST_PHASE_LOG="$phase_log" || lint_rc=$?
if [ "$lint_rc" -ne 1 ]; then
  cat "$stdout_file" >&2
  fail "cargo dylint exit 1 must fail the gate, got $lint_rc"
fi
diff -u <(printf '%s\n' rust-fixture cargo-dylint rust) "$phase_log" \
  || fail 'the lint fixture must complete before workspace linting starts'

# Hosted CI supplies a persistent cache; an explicit override still takes effect.
run_dylint "$fixture/external" DYLINT_CARGO_HOME="$fixture/hosted-cache"
expect "$capture" CARGO_HOME "$fixture/hosted-cache"

# Caller flags may contain the policy flags before a later override. The
# Dylint warning level must be last.
caller_flags='-D warnings -A warnings'
run_dylint "$fixture/external" RUSTFLAGS="$caller_flags"
expect "$capture" RUSTFLAGS unset
expect "$capture" DYLINT_RUSTFLAGS "$caller_flags -D warnings -F scalar_clip -F untyped_web_json --force-warn=test_flake"
expect "$capture" argv "$metadata_args --workspace"

# A mismatched installed version must run `cargo install` without cargo's
# rustc-flag variables. The workspace policy still travels in DYLINT_RUSTFLAGS.
rm -f "$install_capture"
run_dylint "$fixture/external" \
  DYLINT_TEST_LISTED_VERSION='0.0.0' \
  RUSTFLAGS='-Z unstable-options' CARGO_ENCODED_RUSTFLAGS='-D warnings'
expect "$install_capture" RUSTFLAGS unset
expect "$install_capture" CARGO_ENCODED_RUSTFLAGS unset
expect "$install_capture" argv 'install cargo-dylint dylint-link --locked --version 6.4.0 --force'
expect "$capture" RUSTFLAGS unset
expect "$capture" DYLINT_RUSTFLAGS '-Z unstable-options -D warnings -F scalar_clip -F untyped_web_json --force-warn=test_flake'
# A scoped CI lint must check the selected targets, not the whole workspace.
run_dylint "$fixture/external" JMODGUARD_DYLINT_PACKAGES='jmodguard-api jmodguard-integration-tests'
expect "$capture" argv "$metadata_args -p jmodguard-api -p jmodguard-integration-tests"
if run_dylint "$fixture/external" JMODGUARD_DYLINT_PACKAGES='--workspace' >/dev/null 2>&1; then
  fail 'invalid package scope must fail, not become Cargo options'
fi
run_dylint "$fixture/external" JMODGUARD_DYLINT_PACKAGES=''
expect "$capture" argv "$metadata_args --workspace"

# Listings larger than a pipe buffer, with the wanted entries first. If a
# listing is piped into a reader that stops at the first match, the stub is
# killed by SIGPIPE before it finishes and pipefail reports exit 141.
large_listing="$fixture/large-listing"
awk 'BEGIN { for (i = 0; i < 20000; i++) printf "    filler-entry-%05d (available)\n", i }' >"$large_listing"
[ "$(wc -c <"$large_listing")" -gt 262144 ] || fail 'large listing fixture is smaller than intended'
large_state="$fixture/large-listing-toolchain"
touch "$large_state"
run_dylint "$fixture/external" \
  DYLINT_TEST_TOOLCHAIN_STATE="$large_state" DYLINT_TEST_LARGE_COMPONENT_LIST="$large_listing" \
  || fail "large rustup component listing failed dylint (exit $?)"
grep -Fq 'toolchain-nightly-2026-08-20: already-present' "$stdout_file" \
  || fail 'large rustup component listing hid installed components'
[ ! -s "$large_state" ] || fail 'large rustup component listing reinstalled a complete nightly'
rm -f "$install_capture"
run_dylint "$fixture/external" DYLINT_TEST_LARGE_CARGO_LIST="$large_listing" \
  || fail "large cargo install listing failed dylint (exit $?)"
[ ! -f "$install_capture" ] || fail 'large cargo install listing reinstalled matching tools'

# The caller's Git config (including credentials) must reach the lint run
# and its metadata lookup unchanged.
run_dylint "$fixture/external"
expect "$capture" GIT_CONFIG_COUNT unset
expect "$capture" GIT_CONFIG_KEY_0 unset
rm -f "$git_config_log"
caller_helper='!f() { echo username=x; }; f'
run_dylint "$fixture/external" \
  GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=credential.helper GIT_CONFIG_VALUE_0="$caller_helper"
expect "$capture" GIT_CONFIG_COUNT 1
expect "$capture" GIT_CONFIG_KEY_0 credential.helper
expect "$capture" GIT_CONFIG_VALUE_0 "$caller_helper"
expect "$capture" GIT_CONFIG_KEY_1 unset
grep -q '^cargo dylint --all' "$git_config_log" || fail 'cargo dylint run was not logged'
grep -q '^git ls-remote ' "$git_config_log" || fail 'git metadata lookup was not logged'
if grep -Fvq -- 'GIT_CONFIG_COUNT=1 ' "$git_config_log"; then
  fail 'caller git config changed during Dylint'
fi

prefix="$fixture/opt"
pinned_root="$prefix/dylint-6.4.0"
mkdir -p "$pinned_root/bin"
touch "$pinned_root/.crates.toml"
printf '# stub\n' >"$pinned_root/bin/cargo-dylint"
printf '# stub\n' >"$pinned_root/bin/dylint-link"
chmod +x "$pinned_root/bin/cargo-dylint" "$pinned_root/bin/dylint-link"
rm -f "$install_capture"
run_dylint "$fixture/external"
if [ -f "$install_capture" ]; then
  fail 'pinned tools must not run cargo install'
fi
grep -Fq 'dylint: using pinned tools at' "$stdout_file" || fail 'missing pinned tools message'
grep -Fq 'dylint-libs absent' "$stdout_file" || fail 'missing dylint-libs absent message'
run_dylint "$fixture/external" DYLINT_TEST_LARGE_CARGO_LIST="$large_listing" \
  || fail "large pinned cargo install listing failed dylint (exit $?)"
grep -Fq 'dylint: using pinned tools at' "$stdout_file" \
  || fail 'large pinned cargo install listing hid the pinned tools'
[ ! -f "$install_capture" ] || fail 'large pinned cargo install listing ran cargo install'
path_prefix="$(value "$capture" PATH)"
case "$path_prefix" in
  "$pinned_root/bin:"*) ;;
  *) fail "PATH must start with pinned bin: $path_prefix" ;;
esac
expect "$capture" argv "$metadata_args --workspace"

rm -f "$install_capture"
run_dylint "$fixture/external" \
  DYLINT_TEST_ROOT_VERSION='0.0.0' \
  DYLINT_TEST_LISTED_VERSION='0.0.0'
grep -Fq 'unavailable or not 6.4.0' "$stdout_file" || fail 'missing unavailable pinned tools message'
expect "$install_capture" argv 'install cargo-dylint dylint-link --locked --version 6.4.0 --force'

# Load shared dylint helpers without running the main dylint driver.
sed '/^mapfile -t library_tags/,$d' "$fixture/project/scripts/dylint.sh" > "$fixture/setup-functions.sh"
(
  cd "$fixture/project"
  export PATH="$fixture/bin:$PATH"
  export DYLINT_TEST_TOOLCHAIN_STATE="$fixture/nightly-installed"
  # shellcheck source=/dev/null
  source "$fixture/setup-functions.sh"
  ensure_dylint_toolchain
  ! grep -Fxq auto-installed "$DYLINT_TEST_TOOLCHAIN_STATE" \
    || fail 'component check auto-installed the missing nightly'
  jmodguard_dylint_lib_key dylint.toml "$fixture/provisioned-key"
  grep -Fq 'toolchain=nightly-2026-08-20 abcdefabcdefabcdefabcdefabcdefabcdefabcd' "$fixture/provisioned-key" \
    || fail 'provisioning did not produce the installed compiler identity'
  ensure_dylint_toolchain
  [ "$(wc -l < "$DYLINT_TEST_TOOLCHAIN_STATE")" -eq 1 ] \
    || fail 'provisioning reinstalled an already complete nightly'
)

partial_state="$fixture/partial-toolchain"
touch "$partial_state"
run_dylint "$fixture/external" \
  DYLINT_TEST_TOOLCHAIN_STATE="$partial_state" DYLINT_TEST_PARTIAL_COMPONENTS=1
grep -Fq 'toolchain-nightly-2026-08-20: installed' "$stdout_file" \
  || fail 'missing toolchain install for partial components'
[ "$(wc -l < "$partial_state")" -eq 1 ] || fail 'partial toolchain install did not record state'

if run_dylint "$fixture/external" \
  DYLINT_TEST_TOOLCHAIN_STATE="$fixture/missing-toolchain" DYLINT_TEST_RUSTUP_FAIL=1 >/dev/null 2>&1; then
  fail 'rustup install failure must abort dylint'
fi

key_body_file="$fixture/key-body.txt"
lib_key_dir="$prefix/dylint-libs"
sha="$(sha256sum "$fixture/project/dylint.toml" | awk '{print $1}')"
printf 'dylint_toml_sha256=%s\nlints_rev=703f588db3e50ca3519bc9abea2eac2a9308a70d\ntoolchain=nightly-2026-08-20 abcdefabcdefabcdefabcdefabcdefabcdefabcd\n' "$sha" >"$key_body_file"
KEY=$(sha256sum "$key_body_file" | awk '{print substr($1, 1, 32)}')
lib_dir="$lib_key_dir/$KEY"
rm -rf "$lib_key_dir"
mkdir -p "$lib_dir"
cp "$key_body_file" "$lib_dir/key.txt"
tc='nightly-2026-08-20-x86_64-unknown-linux-gnu'
lib_names=(abs_home_path await_holding_span_guard basic_dead_store crate_wide_allow incorrect_matches_operation wrong_serialize_struct_arg)
for name in "${lib_names[@]}"; do
  printf 'x' >"$lib_dir/lib${name}@${tc}.so"
done
prebuilt_args() {
  local dir=$1 name
  printf '%s' 'dylint --no-metadata'
  for name in "${lib_names[@]}"; do
    printf ' --lib-path %s/lib%s@%s.so' "$dir" "$name" "$tc"
  done
  printf ' --fail-on-no-libraries --lib-path %s -- --locked --all-targets --message-format=json --workspace' "$expected_local_lib"
}

run_dylint "$fixture/external"
expect "$capture" argv "$(prebuilt_args "$lib_dir")"
grep -Fq 'using prebuilt libs at' "$stdout_file" || fail 'missing prebuilt libs message'

printf 'x' >"$lib_dir/libextra@${tc}.so"
run_dylint "$fixture/external"
grep -Fq 'does not contain exactly the 6 libraries' "$stdout_file" || fail 'missing extra library message'
expect "$capture" argv "$metadata_args --workspace"
rm -f "$lib_dir/libextra@${tc}.so"

printf 'wrong\n' >"$lib_dir/key.txt"
run_dylint "$fixture/external"
grep -Fq 'missing or key.txt mismatch' "$stdout_file" || fail 'missing key mismatch message'
expect "$capture" argv "$metadata_args --workspace"
cp "$key_body_file" "$lib_dir/key.txt"

rm -f "$lib_dir/libwrong_serialize_struct_arg@${tc}.so"
run_dylint "$fixture/external"
grep -Fq 'does not contain exactly the 6 libraries' "$stdout_file" || fail 'missing six libraries message'
expect "$capture" argv "$metadata_args --workspace"
printf 'x' >"$lib_dir/libwrong_serialize_struct_arg@${tc}.so"

printf '' >"$lib_dir/libbasic_dead_store@${tc}.so"
run_dylint "$fixture/external"
grep -Fq 'does not contain exactly the 6 libraries' "$stdout_file" || fail 'missing six libraries message for empty so'
printf 'x' >"$lib_dir/libbasic_dead_store@${tc}.so"

run_dylint "$fixture/external" DYLINT_TEST_HELP_NO_METADATA=0
grep -Fq 'cargo dylint --help has no --no-metadata' "$stdout_file" || fail 'missing no-metadata help fallback'
expect "$capture" argv "$metadata_args --workspace"

run_dylint "$fixture/external" DYLINT_TEST_RUSTC_FAIL=1
grep -Fq 'key lookup failed' "$stdout_file" || fail 'missing key lookup failed message'
grep -Fq 'library key unavailable' "$stdout_file" || fail 'missing unrecorded library key message'
[ ! -e "$fixture/project/target-dylint/dylint/jmodguard-lib-key.txt" ] \
  || fail 'a failed compiler lookup must not record a library key'
expect "$capture" argv "$metadata_args --workspace"

if run_dylint "$fixture/external" DYLINT_TEST_CURL_FAIL=1 >/dev/null 2>&1; then
  fail 'dylint toolchain lookup failure must abort'
fi
grep -Fq 'dylint toolchain lookup failed' "$stdout_file" \
  || fail 'missing dylint toolchain lookup failed message for curl'

# scripts/ci-dylint-libs.sh publishes the pinned layout dylint.sh consumes on
# hosted runners: the tools from the dylint install root and the six
# metadata-built libraries from the dylint target directory.
cp "$root/scripts/ci-dylint-libs.sh" "$fixture/project/scripts/ci-dylint-libs.sh"
publish_prefix="$fixture/publish-prefix"
publish_cargo="$fixture/publish-cargo"
publish_target="$fixture/publish-target"
provision_stdout="$fixture/provision-stdout"
publish_lib_dir="$publish_prefix/dylint-libs/$KEY"
mkdir -p "$publish_cargo/bin" "$publish_target/dylint/libraries/$tc/release"
printf '#!/bin/sh\nexit 0\n' >"$publish_cargo/bin/cargo-dylint"
printf '#!/bin/sh\nexit 0\n' >"$publish_cargo/bin/dylint-link"
chmod +x "$publish_cargo/bin/cargo-dylint" "$publish_cargo/bin/dylint-link"
printf 'cargo-dylint v6.4.0:\n    cargo-dylint\n\ndylint-link v6.4.0:\n    dylint-link\n' \
  >"$publish_cargo/.crates.toml"
for name in "${lib_names[@]}"; do
  printf 'x' >"$publish_target/dylint/libraries/$tc/release/lib${name}@${tc}.so"
done
# dylint.sh records the build's library key next to its output; the publisher
# reads it instead of looking the key up again.
cp "$key_body_file" "$publish_target/dylint/jmodguard-lib-key.txt"

run_provision() {
  local prefix="$1" cargo_home="$2" target_dir="$3"
  shift 3
  (
    cd "$fixture/project"
    JMODGUARD_CI_PREFIX="$prefix" \
    DYLINT_CARGO_HOME="$cargo_home" \
    CARGO_TARGET_DIR="$target_dir" \
    PATH="$fixture/bin:$PATH" \
    TMPDIR="$fixture/external" \
    env -u JMODGUARD_DYLINT_PACKAGES -u GIT_CONFIG_COUNT -u GIT_CONFIG_KEY_0 -u GIT_CONFIG_VALUE_0 \
      "$@" bash scripts/ci-dylint-libs.sh
  ) >"$provision_stdout" 2>&1
}

run_provision "$publish_prefix" "$publish_cargo" "$publish_target"
grep -Fq "ci-dylint-libs: published pinned dylint 6.4.0 tools to $publish_prefix/dylint-6.4.0" "$provision_stdout" \
  || fail 'provisioning must publish the pinned tools'
grep -Fq "ci-dylint-libs: published prebuilt lint libraries to $publish_lib_dir" "$provision_stdout" \
  || fail 'provisioning must publish the prebuilt libs'
[ -x "$publish_prefix/dylint-6.4.0/bin/cargo-dylint" ] || fail 'published pinned tool binary is missing'
[ -f "$publish_prefix/dylint-6.4.0/.crates.toml" ] || fail 'published pinned crates manifest is missing'
cmp -s "$publish_prefix/dylint-6.4.0/.crates.toml" "$publish_cargo/.crates.toml" \
  || fail 'published pinned tools must come from the dylint install root'
cmp -s "$publish_lib_dir/key.txt" "$key_body_file" || fail 'published libs must carry the computed key'
[ "$(find "$publish_lib_dir" -maxdepth 1 -type f -name '*.so' | wc -l)" -eq 6 ] \
  || fail 'published libs must contain exactly the six libraries'
cmp -s "$publish_lib_dir/libbasic_dead_store@${tc}.so" "$publish_target/dylint/libraries/$tc/release/libbasic_dead_store@${tc}.so" \
  || fail 'published libs must copy the metadata build output'

# A stale or corrupt entry under the same key is replaced, not trusted.
printf 'wrong\n' >"$publish_lib_dir/key.txt"
run_provision "$publish_prefix" "$publish_cargo" "$publish_target"
cmp -s "$publish_lib_dir/key.txt" "$key_body_file" || fail 'provisioning must replace a corrupt lib entry'
[ -z "$(find "$publish_prefix/dylint-libs" -maxdepth 1 -name '.publish.*' -print -quit)" ] \
  || fail 'provisioning must not leave staging directories'

# Publishing is idempotent: a second run reports and keeps the layout.
run_provision "$publish_prefix" "$publish_cargo" "$publish_target"
grep -Fq "ci-dylint-libs: pinned tools already published at $publish_prefix/dylint-6.4.0" "$provision_stdout" \
  || fail 'second provisioning run must report the pinned tools'
grep -Fq "ci-dylint-libs: prebuilt libs already published at $publish_lib_dir" "$provision_stdout" \
  || fail 'second provisioning run must report the prebuilt libs'

# dylint.sh consumes the published layout: pinned tools plus prebuilt libs
# with --no-metadata, with no per-run install and no metadata build.
rm -f "$capture" "$install_capture"
(
  cd "$fixture/project"
  JMODGUARD_CI_PREFIX="$publish_prefix" \
  PATH="$fixture/bin:$PATH" \
  DYLINT_TEST_CAPTURE="$capture" \
  DYLINT_TEST_INSTALL_CAPTURE="$install_capture" \
  DYLINT_TEST_TOOLCHAIN_STATE="$fixture/toolchain-ready" \
  DYLINT_TEST_RECORDER="$fixture/record-git-config.sh" \
  DYLINT_TEST_GIT_CONFIG_LOG="$git_config_log" \
  TMPDIR="$fixture/external" \
  env -u CARGO_TARGET_DIR -u JMODGUARD_DYLINT_PACKAGES -u DYLINT_CARGO_HOME \
    -u GIT_CONFIG_COUNT -u GIT_CONFIG_KEY_0 -u GIT_CONFIG_VALUE_0 \
    bash scripts/dylint.sh >"$stdout_file" 2>&1
)
grep -Fq "dylint: using pinned tools at $publish_prefix/dylint-6.4.0" "$stdout_file" \
  || fail 'dylint must use the published pinned tools'
grep -Fq "dylint: using prebuilt libs at $publish_lib_dir" "$stdout_file" \
  || fail 'dylint must use the published prebuilt libs'
if [ -f "$install_capture" ]; then
  fail 'dylint must not install tools when the published pinned layout is valid'
fi
expect "$capture" argv "$(prebuilt_args "$publish_lib_dir")"
cmp -s "$fixture/project/target-dylint/dylint/jmodguard-lib-key.txt" "$key_body_file" \
  || fail 'dylint must record the library key of its run for the publisher'

# A dylint tag bump moves the pinned tool root for the publisher and dylint.sh
# together: both derive dylint-<tag> from dylint.toml.
cp "$fixture/project/dylint.toml" "$fixture/dylint.toml.orig"
sed -i 's/^tag = "v6\.4\.0"$/tag = "v6.5.0"/' "$fixture/project/dylint.toml"
bump_prefix="$fixture/bump-prefix"
run_provision "$bump_prefix" "$publish_cargo" "$publish_target" DYLINT_TEST_ROOT_VERSION=6.5.0
grep -Fq "ci-dylint-libs: published pinned dylint 6.5.0 tools to $bump_prefix/dylint-6.5.0" "$provision_stdout" \
  || fail 'provisioning must publish the pinned tools for the bumped tag'
run_dylint "$fixture/external" JMODGUARD_CI_PREFIX="$bump_prefix" \
  DYLINT_TEST_ROOT_VERSION=6.5.0 DYLINT_TEST_LISTED_VERSION=6.5.0
grep -Fq "dylint: using pinned tools at $bump_prefix/dylint-6.5.0" "$stdout_file" \
  || fail 'dylint must consume the pinned tools published for the bumped tag'
cp "$fixture/dylint.toml.orig" "$fixture/project/dylint.toml"

# A run that cannot publish a complete layout fails without creating entries:
# actions/cache saves only after a successful job and never re-saves a
# primary-key hit, so an incomplete entry would persist for every later run.
skip_prefix="$fixture/skip-prefix"
if run_provision "$skip_prefix" "$fixture/external/cargo-home" "$fixture/external"; then
  fail 'provisioning without dylint tools must fail'
fi
grep -Fq 'no dylint tools under' "$provision_stdout" || fail 'missing tools must be reported'
[ ! -d "$skip_prefix/dylint-libs" ] || fail 'a failed run must not create dylint-libs'
[ ! -d "$skip_prefix/dylint-6.4.0" ] || fail 'a failed run must not create the pinned tool root'

# Valid tools are not published either when the libraries cannot be.
nolib_target="$fixture/nolib-target"
mkdir -p "$nolib_target/dylint"
cp "$key_body_file" "$nolib_target/dylint/jmodguard-lib-key.txt"
if run_provision "$skip_prefix" "$publish_cargo" "$nolib_target"; then
  fail 'provisioning without metadata-built libraries must fail'
fi
grep -Fq 'has no lib' "$provision_stdout" || fail 'missing libraries must be reported'
[ ! -d "$skip_prefix/dylint-libs" ] || fail 'a failed run must not create dylint-libs'
[ ! -d "$skip_prefix/dylint-6.4.0" ] || fail 'missing libraries must not leave published tools'

# Without the key dylint.sh recorded, the publisher fails; it never looks the
# key up itself, so a network outage or a moved tag cannot reach it.
nokey_target="$fixture/nokey-target"
cp -R "$publish_target" "$nokey_target"
rm -f "$nokey_target/dylint/jmodguard-lib-key.txt"
if run_provision "$skip_prefix" "$publish_cargo" "$nokey_target" DYLINT_TEST_CURL_FAIL=1; then
  fail 'provisioning without a recorded library key must fail'
fi
grep -Fq 'no library key recorded' "$provision_stdout" || fail 'a missing recorded key must be reported'
[ ! -d "$skip_prefix/dylint-libs" ] || fail 'a missing recorded key must not create dylint-libs'
[ ! -d "$skip_prefix/dylint-6.4.0" ] || fail 'a missing recorded key must not leave published tools'

# A network outage after the build cannot fail publishing: the recorded key
# is used as is.
outage_prefix="$fixture/outage-prefix"
run_provision "$outage_prefix" "$publish_cargo" "$publish_target" DYLINT_TEST_CURL_FAIL=1 \
  || fail 'provisioning must not depend on a network lookup'
cmp -s "$outage_prefix/dylint-libs/$KEY/key.txt" "$key_body_file" \
  || fail 'provisioning must publish under the recorded key'

# Verify prebuilt repo-owned test-flake library publishing, cache hit reuse,
# and conditional rust-fixture skipping on unchanged scoped PR runs.
mkdir -p "$fixture/project/tools/dylint/test-flake/src"
printf '[package]\nname = "test_flake"\n' >"$fixture/project/tools/dylint/test-flake/Cargo.toml"
printf 'version = 4\n' >"$fixture/project/tools/dylint/test-flake/Cargo.lock"
printf '// stub\n' >"$fixture/project/tools/dylint/test-flake/src/lib.rs"
local_cache_prefix="$fixture/local-cache-prefix"
local_cache_target="$fixture/local-cache-target"
mkdir -p "$local_cache_target/dylint/libraries/nightly-2026-08-20-x86_64-unknown-linux-gnu/release"
for name in abs_home_path await_holding_span_guard basic_dead_store crate_wide_allow incorrect_matches_operation wrong_serialize_struct_arg; do
  printf 'x' >"$local_cache_target/dylint/libraries/nightly-2026-08-20-x86_64-unknown-linux-gnu/release/lib${name}@nightly-2026-08-20-x86_64-unknown-linux-gnu.so"
done
run_dylint "$fixture/external" JMODGUARD_CI_PREFIX="$local_cache_prefix" CARGO_TARGET_DIR="$local_cache_target"
run_provision "$local_cache_prefix" "$publish_cargo" "$local_cache_target"
grep -Fq "ci-dylint-libs: published prebuilt local lint library to $local_cache_prefix/dylint-local-libs/" "$provision_stdout" \
  || fail 'provisioning must publish prebuilt local test_flake library'
cached_phase_log="$fixture/cached-phase.log"
: >"$cached_phase_log"
run_dylint "$fixture/external" JMODGUARD_CI_PREFIX="$local_cache_prefix" CARGO_TARGET_DIR="$fixture/clean-local-target" \
  JMODGUARD_DYLINT_RUN_FIXTURES=0 DYLINT_TEST_PHASE_LOG="$cached_phase_log"
grep -Fq "dylint: using prebuilt local lint at $local_cache_prefix/dylint-local-libs/" "$stdout_file" \
  || fail 'dylint must reuse prebuilt local lint library on cache hit'
grep -Fq 'dylint: skipping rust-fixture self-test (prebuilt local lint unchanged)' "$stdout_file" \
  || fail 'dylint must skip rust-fixture when prebuilt local lint is cached and JMODGUARD_DYLINT_RUN_FIXTURES=0'
diff -u <(printf '%s\n' cargo-dylint rust) "$cached_phase_log" \
  || fail 'cached scoped run must skip rust-fixture and still run cargo-dylint + rust'
: >"$cached_phase_log"
run_dylint "$fixture/external" JMODGUARD_CI_PREFIX="$local_cache_prefix" CARGO_TARGET_DIR="$fixture/clean-local-target" \
  JMODGUARD_DYLINT_RUN_FIXTURES=1 DYLINT_TEST_PHASE_LOG="$cached_phase_log"
diff -u <(printf '%s\n' rust-fixture cargo-dylint rust) "$cached_phase_log" \
  || fail 'full dylint run must still run rust-fixture even when local lint is cached'

while IFS= read -r line; do
  if [[ "$line" == *dylint-libs* || "$line" == *dylint-local-libs* ]]; then
    if [[ "$line" == *'rm '* ]] || [[ "$line" == *'mv '* ]] || [[ "$line" == *'cp '* ]] || [[ "$line" == *'>'* ]]; then
      fail "dylint.sh must not mutate dylint-libs/dylint-local-libs: $line"
    fi
  fi
done <"$fixture/project/scripts/dylint.sh"

echo 'dylint test: isolated temporary directory and caller flags verified'
