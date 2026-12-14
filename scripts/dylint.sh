#!/usr/bin/env bash
# Run the libraries pinned in dylint.toml.
# Install cargo-dylint and dylint-link from source at the same version.
# Prebuilt binaries look for the dylint driver sources at the path where
# they were built, so `cargo binstall` fails when it has to build a driver.
set -euo pipefail

root="$(git rev-parse --show-toplevel 2>/dev/null || true)"
if [ -z "$root" ]; then
  root="$(cd "$(dirname "$0")/.." && pwd)"
fi
cd "$root"

if [ -z "${JMODGUARD_CI_PREFIX:-}" ]; then
  if [ -n "${HOME:-}" ]; then
    JMODGUARD_CI_PREFIX="$HOME/.cache/jmodguard-ci"
  else
    JMODGUARD_CI_PREFIX=/opt/jmodguard-ci
  fi
fi

# BEGIN dylint-lib-key
# Discovers source metadata without requiring the lint toolchain to be installed.
jmodguard_dylint_lib_metadata() {
  local toml=$1 version lints_rev channel toml_sha
  local remote_lines peeled toolchain_toml
  version=$(awk '
    /^\[\[workspace\.metadata\.dylint\.libraries\]\]/ { inlib = 1; next }
    inlib && /^\[/ { inlib = 0 }
    inlib && /^tag = "/ {
      line = $0
      sub(/^tag = "v/, "", line)
      sub(/".*$/, "", line)
      print line
    }
  ' "$toml") || return 1
  [ -n "$version" ] || return 1
  [ "$(printf '%s\n' "$version" | sort -u | wc -l)" -eq 1 ] || return 1
  version=$(printf '%s\n' "$version" | head -n 1)
  toml_sha=$(sha256sum "$toml" | awk '{print $1}') || return 1
  remote_lines=$(git ls-remote https://github.com/trailofbits/dylint.git "refs/tags/v${version}") || return 1
  peeled=$(printf '%s\n' "$remote_lines" | awk '$2 ~ /\^\{\}$/ {print $1; exit}')
  if [ -n "$peeled" ]; then
    lints_rev=$peeled
  else
    lints_rev=$(printf '%s\n' "$remote_lines" | awk 'NR==1 {print $1}')
  fi
  [ -n "$lints_rev" ] || return 1
  toolchain_toml=$(curl -fsSL "https://raw.githubusercontent.com/trailofbits/dylint/${lints_rev}/examples/general/rust-toolchain.toml") || return 1
  channel=$(printf '%s\n' "$toolchain_toml" | awk -F'"' '/^channel = / {print $2; exit}')
  [ -n "$channel" ] || return 1
  printf 'dylint_toml_sha256=%s\n' "$toml_sha"
  printf 'lints_rev=%s\n' "$lints_rev"
  printf 'toolchain=%s\n' "$channel"
}

# Writes key.txt to $2 from $1, the output of jmodguard_dylint_lib_metadata.
# Returns 1, writing nothing, when the lint compiler identity is unavailable.
jmodguard_dylint_lib_key_from_metadata() {
  local metadata=$1 channel vv commit_hash
  channel=$(printf '%s\n' "$metadata" | sed -n 's/^toolchain=//p')
  vv=$(rustc "+${channel}" -vV) || return 1
  commit_hash=$(printf '%s\n' "$vv" | awk '/^commit-hash: / {print $2; exit}')
  [ -n "$commit_hash" ] || return 1
  printf '%s %s\n' "$metadata" "$commit_hash" >"$2"
}

# Writes key.txt to $2. $1 is the repo dylint.toml. Returns 1 on lookup failure.
jmodguard_dylint_lib_key() {
  local metadata
  metadata=$(jmodguard_dylint_lib_metadata "$1") || return 1
  jmodguard_dylint_lib_key_from_metadata "$metadata" "$2"
}
# END dylint-lib-key

dylint_lib_names=(
  abs_home_path
  await_holding_span_guard
  basic_dead_store
  crate_wide_allow
  incorrect_matches_operation
  wrong_serialize_struct_arg
)

# Capture a command's whole listing before matching it. Piping the command into
# a reader that exits at the first match can kill the writer with SIGPIPE, and
# pipefail then turns a found entry into a failure (exit 141).
# Without RUSTUP_AUTO_INSTALL=0, rustup auto-installs a missing toolchain to
# answer `component list`, which it deprecates. A missing toolchain must fail
# the check instead, so ensure_dylint_toolchain installs it explicitly. The
# "not installed" error is the expected cold-runner state, so it is not shown.
toolchain_components_installed() {
  local channel="$1"
  shift
  local comp needle components missing=0
  components="$(RUSTUP_AUTO_INSTALL=0 rustup component list --toolchain "$channel" 2>/dev/null)" || return 1
  for comp in "$@"; do
    needle=$comp
    if [ "$comp" = llvm-tools-preview ]; then
      needle=llvm-tools
    fi
    if ! awk -v c="$needle" '$1 ~ "^" c "-" && /\(installed\)/ { found=1; exit } END { exit !found }' <<<"$components"; then
      missing=1
    fi
  done
  [ "$missing" -eq 0 ]
}

# Sets dylint_lib_metadata for the run's library key.
ensure_dylint_toolchain() {
  local metadata channel
  if ! metadata=$(jmodguard_dylint_lib_metadata dylint.toml); then
    echo "dylint: dylint toolchain lookup failed" >&2
    exit 1
  fi
  dylint_lib_metadata=$metadata
  channel=$(printf '%s\n' "$metadata" | sed -n 's/^toolchain=//p')
  if toolchain_components_installed "$channel" llvm-tools-preview rustc-dev; then
    echo "toolchain-${channel}: already-present"
  else
    rustup toolchain install "$channel" --profile minimal --component llvm-tools-preview,rustc-dev
    echo "toolchain-${channel}: installed"
  fi
}

read_library_tags() {
  awk '
    /^\[\[workspace\.metadata\.dylint\.libraries\]\]/ { inlib = 1; next }
    inlib && /^\[/ { inlib = 0 }
    inlib && /^tag = "/ {
      line = $0
      sub(/^tag = "v/, "", line)
      sub(/".*$/, "", line)
      print line
    }
  ' dylint.toml
}

mapfile -t library_tags < <(read_library_tags)
if [ "${#library_tags[@]}" -eq 0 ]; then
  echo "dylint: could not read library tag from dylint.toml" >&2
  exit 1
fi
version="${library_tags[0]}"
if [ "${#library_tags[@]}" -gt 1 ]; then
  for tag in "${library_tags[@]}"; do
    if [ "$tag" != "$version" ]; then
      echo "dylint: dylint.toml has multiple library tags; use one tag for all [[workspace.metadata.dylint.libraries]] entries" >&2
      exit 1
    fi
  done
fi

# The pinned tool layout for this tag. scripts/ci-dylint-libs.sh sources this
# prefix and publishes to the same directory, so both follow a tag bump.
dylint_pinned_root="$JMODGUARD_CI_PREFIX/dylint-${version}"

# The selector supplies known workspace packages for an affected-only CI job.
# Direct/local invocations and global changes default to the full workspace.
package_args=(--workspace)
if [ -n "${JMODGUARD_DYLINT_PACKAGES:-}" ]; then
  package_args=()
  read -r -a packages <<<"$JMODGUARD_DYLINT_PACKAGES"
  for package in "${packages[@]}"; do
    case "$package" in
      jmodguard|jmodguard-api|jmodguard-bot|jmodguard-runtime|jmodguard-updater|jmodguard-integration-tests)
        package_args+=(-p "$package") ;;
      *) echo "dylint: unknown package scope: $package" >&2; exit 2 ;;
    esac
  done
  [ "${#package_args[@]}" -gt 0 ] || { echo 'dylint: empty package scope' >&2; exit 2; }
fi

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target-dylint}"
# This run's library key, recorded before any library build from the same
# metadata lookup that selects the lint toolchain. scripts/ci-dylint-libs.sh
# sources this prefix and publishes the build output under this key, so it
# needs no second lookup that could fail, stall, or resolve a moved tag.
dylint_build_key="$CARGO_TARGET_DIR/dylint/jmodguard-lib-key.txt"
dylint_local_build_key="$CARGO_TARGET_DIR/dylint/jmodguard-local-lib-key.txt"

# Give lint-tool dependency resolution its own CARGO_HOME so it cannot race
# ordinary Cargo dependency checkouts during local or hosted checks.
scratch="${TMPDIR:-$root/.tmp/dylint}"
mkdir -p "$scratch"
export CARGO_HOME="${DYLINT_CARGO_HOME:-$scratch/cargo-home}"
mkdir -p "$CARGO_HOME"

# cargo-dylint creates temporary packages under TMPDIR while resolving git
# libraries. Inside this repository those trees must stay outside the Cargo
# workspace root or Cargo walks up to the root [workspace] and rejects
# unlisted members. The rustc driver is built separately and cached under
# $HOME/.dylint_drivers (or DYLINT_DRIVER_PATH), not in this TMPDIR.
dylint_tmpdir="$(cd -P "$scratch" && pwd)"
root="$(cd -P "$root" && pwd)"
case "$dylint_tmpdir/" in
  "$root/"*) dylint_tmpdir=/tmp ;;
esac

# `cargo-dylint -V` is not a version flag: Cargo only prints it for
# `cargo dylint -V`. `dylint-link` is a linker wrapper and has no version
# flag, so read both versions from `cargo install --list`.
installed_version() {
  local list
  list="$(cargo install --list 2>/dev/null)" || return
  listed_crate_version "$1" "$list"
}

installed_version_root() {
  local list
  list="$(cargo install --list --root "$2" 2>/dev/null)" || return
  listed_crate_version "$1" "$list"
}

# Reads the captured listing; see toolchain_components_installed.
listed_crate_version() {
  awk -v crate="$1" '
    $1 == crate {
      ver = $2
      sub(/^v/, "", ver)
      sub(/:$/, "", ver)
      print ver
      exit
    }
  ' <<<"$2"
}

dylint_lib_key_digest() {
  sha256sum "$1" | awk '{print substr($1, 1, 32)}'
}

dylint_lib_toolchain_from_key() {
  local key_file=$1 channel host vv
  channel=$(awk '/^toolchain=/ { line=$0; sub(/^toolchain=/, "", line); print line; exit }' "$key_file" | awk '{print $1}')
  vv=$(rustc "+${channel}" -vV)
  host=$(printf '%s\n' "$vv" | awk '/^host: / {print $2; exit}')
  printf '%s-%s' "$channel" "$host"
}

dylint_prebuilt_lib_dir_valid() {
  local lib_dir=$1 key_file=$2 lib_toolchain name fname so_count
  if [ ! -f "$lib_dir/key.txt" ]; then
    return 1
  fi
  if ! cmp -s "$lib_dir/key.txt" "$key_file"; then
    return 1
  fi
  lib_toolchain=$(dylint_lib_toolchain_from_key "$key_file")
  for name in "${dylint_lib_names[@]}"; do
    fname="lib${name}@${lib_toolchain}.so"
    if [ ! -s "$lib_dir/$fname" ]; then
      return 1
    fi
  done
  so_count=$(find "$lib_dir" -maxdepth 1 -type f -name '*.so' | wc -l)
  [ "$so_count" -eq 6 ]
}

# Compute a content+toolchain key for the repo-owned test-flake lint crate.
# Returns 1 when Cargo.toml or the toolchain key is absent.
jmodguard_dylint_local_lib_key() {
  local build_key=$1 out_file=$2
  local toolchain_line hash_input src_sha
  [ -s "$build_key" ] || return 1
  [ -f tools/dylint/test-flake/Cargo.toml ] || return 1
  [ -f tools/dylint/test-flake/Cargo.lock ] || return 1
  toolchain_line=$(grep '^toolchain=' "$build_key" | head -n 1)
  [ -n "$toolchain_line" ] || return 1
  hash_input="$(
    sha256sum tools/dylint/test-flake/Cargo.toml tools/dylint/test-flake/Cargo.lock
    if [ -d tools/dylint/test-flake/src ]; then
      find tools/dylint/test-flake/src -type f -print0 | LC_ALL=C sort -z | xargs -0 -r sha256sum
    fi
  )" || return 1
  src_sha=$(printf '%s\n' "$hash_input" | sha256sum | awk '{print $1}') || return 1
  printf 'local_test_flake_sha256=%s\n%s\n' "$src_sha" "$toolchain_line" >"$out_file"
}

dylint_prebuilt_local_lib_valid() {
  local lib_dir=$1 key_file=$2 lib_toolchain fname so_count
  if [ ! -f "$lib_dir/key.txt" ]; then
    return 1
  fi
  if ! cmp -s "$lib_dir/key.txt" "$key_file"; then
    return 1
  fi
  lib_toolchain=$(dylint_lib_toolchain_from_key "$key_file")
  fname="libtest_flake@${lib_toolchain}.so"
  [ -s "$lib_dir/$fname" ] || return 1
  so_count=$(find "$lib_dir" -maxdepth 1 -type f -name '*.so' | wc -l)
  [ "$so_count" -eq 1 ]
}

pinned_root="$dylint_pinned_root"
pinned_ok=0
if [ -f "$pinned_root/.crates.toml" ] \
  && [ -x "$pinned_root/bin/cargo-dylint" ] \
  && [ -x "$pinned_root/bin/dylint-link" ]; then
  got_cd="$(installed_version_root cargo-dylint "$pinned_root")"
  got_dl="$(installed_version_root dylint-link "$pinned_root")"
  if [ "$got_cd" = "$version" ] && [ "$got_dl" = "$version" ]; then
    pinned_ok=1
  fi
fi

if [ "$pinned_ok" -eq 1 ]; then
  echo "dylint: using pinned tools at $pinned_root (cargo-dylint $version, dylint-link $version)"
  export PATH="$pinned_root/bin:$PATH"
else
  echo "dylint: pinned tools at $pinned_root unavailable or not $version; using per-run install"
  need_install=0
  for crate in cargo-dylint dylint-link; do
    got="$(installed_version "$crate")"
    if [ "$got" != "$version" ]; then
      need_install=1
    fi
  done

  if [ "$need_install" -eq 1 ]; then
    echo "dylint: installing cargo-dylint and dylint-link ${version} from source"
    # Cargo-wide rustc flags are not for this tool build. The workspace
    # check below uses DYLINT_RUSTFLAGS.
    env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS \
      cargo install cargo-dylint dylint-link --locked --version "$version" --force
  fi
fi

# DYLINT_RUSTFLAGS reaches rustc only for workspace packages through
# RUSTC_WORKSPACE_WRAPPER. Set the warning level after any caller flags.
# Forbid `scalar_clip` (so `Chars::take` cannot be bypassed) and
# `untyped_web_json` (so production web handlers cannot return untyped
# `axum::Json<serde_json::Value>`) with `#[allow]` or `#[expect]`. Keep
# `test_flake` visible even with an inline allow so the policy gate below
# enforces allowlist shrinkage.
dylint_rustflags="${RUSTFLAGS:+$RUSTFLAGS }-D warnings -F scalar_clip -F untyped_web_json --force-warn=test_flake"

ensure_dylint_toolchain

mkdir -p "$(dirname "$dylint_build_key")"
rm -f "$dylint_build_key"
if ! jmodguard_dylint_lib_key_from_metadata "$dylint_lib_metadata" "$dylint_build_key"; then
  rm -f "$dylint_build_key"
  echo "dylint: library key unavailable; this run's libraries cannot be published"
fi

use_prebuilt=0
lib_dir=""
if [ ! -d "$JMODGUARD_CI_PREFIX/dylint-libs" ]; then
  echo "dylint: prebuilt libs skipped: $JMODGUARD_CI_PREFIX/dylint-libs absent; using metadata build"
else
  key_file="$dylint_build_key"
  if [ ! -s "$key_file" ]; then
    echo "dylint: prebuilt libs skipped: key lookup failed; using metadata build"
  else
    KEY=$(dylint_lib_key_digest "$key_file")
    lib_dir="$JMODGUARD_CI_PREFIX/dylint-libs/$KEY"
    if [ ! -d "$lib_dir" ] || ! cmp -s "$lib_dir/key.txt" "$key_file" 2>/dev/null; then
      echo "dylint: prebuilt libs skipped: $JMODGUARD_CI_PREFIX/dylint-libs/$KEY missing or key.txt mismatch; using metadata build"
    elif ! dylint_prebuilt_lib_dir_valid "$lib_dir" "$key_file"; then
      echo "dylint: prebuilt libs skipped: $JMODGUARD_CI_PREFIX/dylint-libs/$KEY does not contain exactly the 6 libraries; using metadata build"
    else
      if cargo dylint --help >/dev/null 2>&1 && cargo dylint --help | grep -Fq -- '--no-metadata'; then
        use_prebuilt=1
      else
        echo "dylint: prebuilt libs skipped: cargo dylint --help has no --no-metadata; using metadata build"
      fi
    fi
  fi
fi

# Reuse the prebuilt repo-owned test-flake library from the CI tool cache when
# its sources and pinned nightly toolchain match; otherwise build from source.
local_lint_target="$(realpath -m "$CARGO_TARGET_DIR/dylint/test-flake")"
channel=$(printf '%s\n' "$dylint_lib_metadata" | sed -n 's/^toolchain=//p')
host=$(rustc "+$channel" --print host-tuple)
rm -f "$dylint_local_build_key"
local_lint=""
local_lint_cached=0
if jmodguard_dylint_local_lib_key "$dylint_build_key" "$dylint_local_build_key"; then
  local_key=$(dylint_lib_key_digest "$dylint_local_build_key")
  local_lib_dir="$JMODGUARD_CI_PREFIX/dylint-local-libs/$local_key"
  if [ -d "$local_lib_dir" ] && dylint_prebuilt_local_lib_valid "$local_lib_dir" "$dylint_local_build_key"; then
    local_lint="$local_lib_dir/libtest_flake@$channel-$host.so"
    local_lint_cached=1
    echo "dylint: using prebuilt local lint at $local_lib_dir"
  fi
fi
if [ "$local_lint_cached" -eq 0 ]; then
  (
    cd tools/dylint/test-flake
    env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS \
      PATH="$PATH:$CARGO_HOME/bin" CARGO_TARGET_DIR="$local_lint_target" \
      cargo "+$channel" build --locked
  )
  local_lint="$local_lint_target/debug/libtest_flake@$channel-$host.so"
fi
[ -s "$local_lint" ] || { echo "dylint: missing repo-owned lint library" >&2; exit 1; }

if [ "$local_lint_cached" -eq 0 ] || [ "${JMODGUARD_DYLINT_RUN_FIXTURES:-1}" != 0 ]; then
  TMPDIR="$dylint_tmpdir" node scripts/check-test-flakes.mjs rust-fixture "$local_lint"
else
  echo "dylint: skipping rust-fixture self-test (prebuilt local lint unchanged)"
fi

if [ "$use_prebuilt" -eq 1 ]; then
  echo "dylint: using prebuilt libs at $lib_dir"
  lib_toolchain=$(dylint_lib_toolchain_from_key "$dylint_build_key")
  lib_args=()
  for name in "${dylint_lib_names[@]}"; do
    lib_args+=(--lib-path "$lib_dir/lib${name}@${lib_toolchain}.so")
  done
  selection=(--no-metadata "${lib_args[@]}")
else
  selection=(--all)
fi
echo "dylint: cargo dylint ${selection[*]} --lib-path $local_lint -- --locked --all-targets ${package_args[*]}"
env -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS \
  TMPDIR="$dylint_tmpdir" DYLINT_RUSTFLAGS="$dylint_rustflags" \
  cargo dylint "${selection[@]}" --fail-on-no-libraries --lib-path "$local_lint" \
    -- --locked --all-targets --message-format=json "${package_args[@]}" \
  | TMPDIR="$dylint_tmpdir" node scripts/check-test-flakes.mjs rust "$local_lint" "${package_args[@]}"
