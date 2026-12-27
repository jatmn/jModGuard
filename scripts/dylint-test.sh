#!/usr/bin/env bash
# Run dylint.sh and ci-dylint-libs.sh with stub tools: a cold runner, the
# publication of its build output, and a later run on the published cache.
set -euo pipefail
# The rustup stub auto-installs unless RUSTUP_AUTO_INSTALL=0. Only dylint.sh
# may set it, or an inherited value would hide a check that auto-installs.
unset RUSTUP_AUTO_INSTALL

root="$(git rev-parse --show-toplevel)"
fixture="$(mktemp -d "${TMPDIR:-/tmp}/jmodguard-dylint-test.XXXXXX")"
trap 'rm -rf "$fixture"' EXIT
project="$fixture/project"
prefix="$fixture/cache"
target="$fixture/target"
calls="$fixture/calls"
output="$fixture/output"
lib_suffix=@nightly-2026-08-20-x86_64-unknown-linux-gnu.so
lib_names=(abs_home_path await_holding_span_guard basic_dead_store crate_wide_allow incorrect_matches_operation wrong_serialize_struct_arg)

fail() {
  echo "dylint test: $*" >&2
  cat "$output" >&2
  exit 1
}

mkdir -p "$project/scripts" "$project/tools/dylint/test-flake" "$fixture/bin"
git init -q "$project"
cp "$root/scripts/dylint.sh" "$root/scripts/ci-dylint-libs.sh" "$project/scripts/"
touch "$project/tools/dylint/test-flake/Cargo.toml" "$project/tools/dylint/test-flake/Cargo.lock"
printf '[[workspace.metadata.dylint.libraries]]\ntag = "v6.4.0"\n' >"$project/dylint.toml"

# #459: a listing larger than a pipe buffer kills its writer with SIGPIPE when
# the reader stops at the first match.
awk 'BEGIN { for (i = 0; i < 20000; i++) print "filler-entry (available)" }' >"$fixture/filler"

cat >"$fixture/bin/cargo" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
write_lib() { mkdir -p "$1" && printf 'x' >"$1/lib$2$STUB_LIB_SUFFIX"; }
case "$*" in
  'install --list'*)
    crates="${4:-$CARGO_HOME}/.crates.toml"
    [ ! -f "$crates" ] || cat "$crates"
    exec cat "$STUB_FILLER" ;;
  'dylint --help') echo '--no-metadata'; exit ;;
esac
if [ -n "${RUSTFLAGS+x}${CARGO_ENCODED_RUSTFLAGS+x}" ]; then
  echo "rustc flags reached: cargo $*" >&2
  exit 1
fi
case "$1" in
  +nightly-2026-08-20) write_lib "$CARGO_TARGET_DIR/debug" test_flake ;;
  install)
    echo "cargo $*" >>"$STUB_CALLS"
    mkdir -p "$CARGO_HOME/bin"
    printf 'cargo-dylint v6.4.0:\ndylint-link v6.4.0:\n' >"$CARGO_HOME/.crates.toml"
    touch "$CARGO_HOME/bin/cargo-dylint" "$CARGO_HOME/bin/dylint-link"
    chmod +x "$CARGO_HOME/bin/"* ;;
  dylint)
    echo "TMPDIR=$TMPDIR DYLINT_RUSTFLAGS=$DYLINT_RUSTFLAGS" >"$STUB_CALLS.env"
    echo "cargo $*" >>"$STUB_CALLS"
    if [ "$2" = --all ]; then
      for name in $STUB_LIB_NAMES; do
        write_lib "$CARGO_TARGET_DIR/dylint/libraries/nightly-2026-08-20-x86_64-unknown-linux-gnu/release" "$name"
      done
    fi
    exit "${STUB_LINT_STATUS:-0}" ;;
esac
SH

# The lint output is piped into `check-test-flakes.mjs rust`.
cat >"$fixture/bin/node" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
[ -s "$3" ]
[ "$2" != rust ] || cat >/dev/null
echo "node $2" >>"$STUB_CALLS"
SH

cat >"$fixture/bin/git" <<'SH'
#!/usr/bin/env bash
[ "$1" = ls-remote ] || exec /usr/bin/git "$@"
echo '703f588db3e50ca3519bc9abea2eac2a9308a70d refs/tags/v6.4.0'
SH

cat >"$fixture/bin/curl" <<'SH'
#!/usr/bin/env bash
echo 'channel = "nightly-2026-08-20"'
SH

cat >"$fixture/bin/rustc" <<'SH'
#!/usr/bin/env bash
case "$2" in
  -vV) printf 'commit-hash: abcdef\nhost: x86_64-unknown-linux-gnu\n' ;;
  --print) echo x86_64-unknown-linux-gnu ;;
esac
SH

# #547: like rustup, `component list` installs a missing toolchain without the
# requested components unless RUSTUP_AUTO_INSTALL=0.
cat >"$fixture/bin/rustup" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
if [ "$1" = toolchain ]; then
  echo "rustup $*" >>"$STUB_CALLS"
  touch "$STUB_TOOLCHAIN"
elif [ -f "$STUB_TOOLCHAIN" ]; then
  printf '%s-x86_64-unknown-linux-gnu (installed)\n' llvm-tools rustc-dev
  cat "$STUB_FILLER"
elif [ "${RUSTUP_AUTO_INSTALL:-1}" = 0 ]; then
  exit 1
else
  echo 'rustup auto-install' >>"$STUB_CALLS"
fi
SH
chmod +x "$fixture/bin/"*

# Run a project script with the given environment changes.
run() {
  local script="$1"
  shift
  : >"$calls"
  (
    cd "$project"
    env -u JMODGUARD_DYLINT_PACKAGES -u JMODGUARD_DYLINT_RUN_FIXTURES -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS \
      PATH="$fixture/bin:$PATH" TMPDIR="$project/.tmp" DYLINT_CARGO_HOME="$fixture/cargo-home" \
      CARGO_TARGET_DIR="$target" JMODGUARD_CI_PREFIX="$prefix" STUB_CALLS="$calls" \
      STUB_FILLER="$fixture/filler" STUB_TOOLCHAIN="$fixture/toolchain" \
      STUB_LIB_SUFFIX="$lib_suffix" STUB_LIB_NAMES="${lib_names[*]}" \
      "$@" bash "scripts/$script"
  ) >"$output" 2>&1
}

expect_calls() {
  diff -u - "$calls" || fail "$1: unexpected commands"
}

mkdir "$project/.tmp"
lint_args='-- --locked --all-targets --message-format=json'
built_lint="$target/dylint/test-flake/debug/libtest_flake$lib_suffix"

run dylint.sh RUSTFLAGS='-A warnings' CARGO_ENCODED_RUSTFLAGS='-A warnings' || fail 'the cold run failed'
expect_calls 'cold run' <<CALLS
cargo install cargo-dylint dylint-link --locked --version 6.4.0 --force
rustup toolchain install nightly-2026-08-20 --profile minimal --component llvm-tools-preview,rustc-dev
node rust-fixture
cargo dylint --all --fail-on-no-libraries --lib-path $built_lint $lint_args --workspace
node rust
CALLS
# Temporary packages must stay outside the workspace, and the policy flags
# must follow the caller's flags.
[ "$(cat "$calls.env")" = 'TMPDIR=/tmp DYLINT_RUSTFLAGS=-A warnings -D warnings -F scalar_clip -F untyped_web_json --force-warn=test_flake' ] \
  || fail "wrong lint environment: $(cat "$calls.env")"

# actions/cache never replaces a saved entry, so publish everything or nothing.
built_lib="$(echo "$target"/dylint/libraries/*/release/libbasic_dead_store*)"
mv "$built_lib" "$fixture/held-lib"
if run ci-dylint-libs.sh; then fail 'published an incomplete build'; fi
[ ! -e "$prefix" ] || fail 'a failed publication left a partial cache'
mv "$fixture/held-lib" "$built_lib"
run ci-dylint-libs.sh || fail 'publication failed'
lib_key="$(echo "$prefix"/dylint-libs/*/key.txt)"
local_key="$(echo "$prefix"/dylint-local-libs/*/key.txt)"

# #546: the next runner must reuse the tools and libraries.
rm -rf "$target" "$fixture/cargo-home"
lib_args=()
for name in "${lib_names[@]}"; do
  lib_args+=(--lib-path "${lib_key%/key.txt}/lib$name$lib_suffix")
done
cached_lint="cargo dylint --no-metadata ${lib_args[*]} --fail-on-no-libraries --lib-path ${local_key%/key.txt}/libtest_flake$lib_suffix $lint_args"
run dylint.sh JMODGUARD_DYLINT_RUN_FIXTURES=0 JMODGUARD_DYLINT_PACKAGES='jmodguard-api jmodguard-bot' \
  || fail 'the cached run failed'
expect_calls 'cached run' <<CALLS
$cached_lint -p jmodguard-api -p jmodguard-bot
node rust
CALLS
# A full run must still prove the lints on their fixtures.
run dylint.sh JMODGUARD_DYLINT_RUN_FIXTURES=1 || fail 'the full cached run failed'
expect_calls 'full cached run' <<CALLS
node rust-fixture
$cached_lint --workspace
node rust
CALLS

# Libraries built for another key must not decide this run.
echo stale >"$lib_key"
echo stale >"$local_key"
run dylint.sh JMODGUARD_DYLINT_RUN_FIXTURES=0 || fail 'the run with a stale cache failed'
expect_calls 'stale cache' <<CALLS
node rust-fixture
cargo dylint --all --fail-on-no-libraries --lib-path $built_lint $lint_args --workspace
node rust
CALLS

if run dylint.sh STUB_LINT_STATUS=1; then fail 'a lint failure passed'; fi
if run dylint.sh JMODGUARD_DYLINT_PACKAGES=--workspace; then fail 'an unknown package scope passed'; fi

echo 'dylint test: cold, cached, stale and failing runs verified'
