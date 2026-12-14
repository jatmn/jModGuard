#!/usr/bin/env bash
# Configure an ephemeral hosted runner; local preflight keeps its own environment.
set -euo pipefail
[[ "${GITHUB_ACTIONS:-}" == true && "${RUNNER_ENVIRONMENT:-}" == github-hosted ]] || {
  echo 'ci-setup requires a GitHub-hosted runner' >&2; exit 1;
}
case "${1:-false}" in true|false) ;; *) exit 2 ;; esac
mkdir -p "$RUNNER_TEMP/jmodguard" "$HOME/.cache/jmodguard-ci/dylint-drivers"
{
  echo "TMPDIR=$RUNNER_TEMP/jmodguard"
  echo "JMODGUARD_CI_PREFIX=$HOME/.cache/jmodguard-ci"
  echo "JMODGUARD_PREFLIGHT_CARGO_TOOL_ROOT=$HOME/.cache/jmodguard-ci/tools"
  echo "DYLINT_CARGO_HOME=$HOME/.cache/jmodguard-ci/dylint-cargo"
  echo "DYLINT_DRIVER_PATH=$HOME/.cache/jmodguard-ci/dylint-drivers"
} >>"$GITHUB_ENV"
if [[ "$1" == true ]]; then
  # Rust service/linker outputs need room; these Android SDKs are unused here.
  # Deleting them is one to two minutes of metadata I/O, so pay for it only on
  # a runner without that room, and then before any Rust work starts. The
  # heaviest job writes about 7 GiB of toolchains, crate sources and outputs.
  need_kb=$((12 * 1024 * 1024))
  free_kb="$(df --output=avail -k . | tail -n 1 | tr -d '[:space:]')"
  [[ "$free_kb" =~ ^[0-9]+$ ]] || { echo 'ci-setup: cannot read free disk space' >&2; exit 1; }
  if (( free_kb < need_kb )); then
    echo "ci-setup: $((free_kb / 1048576)) GiB free, below the $((need_kb / 1048576)) GiB threshold; deleting the unused Android SDKs"
    sudo rm -rf /usr/local/lib/android
  else
    echo "ci-setup: $((free_kb / 1048576)) GiB free; keeping the unused Android SDKs"
  fi
  toolchain="$(awk -F '\"' '/^channel = / {print $2; exit}' rust-toolchain.toml)"
  [[ -n "$toolchain" ]] || exit 1
  for attempt in 1 2 3; do
    if rustup toolchain install "$toolchain" --profile minimal --component clippy,rustfmt; then
      break
    else
      status=$?
    fi
    if (( attempt == 3 )); then
      exit "$status"
    fi
    delay=$((5 * attempt))
    echo "ci-setup: rustup install attempt $attempt failed (exit $status); retrying in ${delay}s" >&2
    sleep "$delay"
  done
  # Keep only the pinned toolchain installed before Swatinem/rust-cache hashes
  # installed Rust versions; otherwise runner image rollouts with a newer
  # preinstalled stable toolchain split the cache key and miss main's cache.
  rustup default "$toolchain"
  installed_toolchains="$(rustup toolchain list | awk '{print $1}')"
  while IFS= read -r installed; do
    [[ -n "$installed" ]] || continue
    case "$installed" in
      "$toolchain"|"${toolchain}"-*) continue ;;
    esac
    rustup toolchain uninstall "$installed"
  done <<<"$installed_toolchains"
fi
if [[ "${NEED_NEXTEST:-false}" == true ]]; then
  # Prebuilt, checksum-pinned runner: avoid compiling tools or launching Cargo per test.
  nextest_archive="$RUNNER_TEMP/jmodguard/nextest.tar.gz"
  curl --fail --silent --show-error --location --retry 3 \
    --connect-timeout 10 --max-time 60 --retry-max-time 120 \
    https://github.com/nextest-rs/nextest/releases/download/cargo-nextest-0.9.152/cargo-nextest-0.9.152-x86_64-unknown-linux-gnu.tar.gz \
    --output "$nextest_archive"
  echo "d039b43c3e0958441b6ad0a39c8884d018b3d2e8fb9928f209074b1100b5e17a  $nextest_archive" | sha256sum --check
  mkdir -p "$RUNNER_TEMP/jmodguard/bin"
  tar -xzf "$nextest_archive" -C "$RUNNER_TEMP/jmodguard/bin" cargo-nextest
  "$RUNNER_TEMP/jmodguard/bin/cargo-nextest" --version
  echo "$RUNNER_TEMP/jmodguard/bin" >>"$GITHUB_PATH"
fi
if [[ "${NEED_Z3:-false}" == true ]]; then
  z3_version="4.15.4"
  z3_archive_sha256="a41b690e89c343931471506cdc6d957b6044a200fd2d240cc017432afdff7d3e"
  z3_bin_sha256="44c00197fc576e02775a493dad255a20bb41fa5b4c47378a5f9d090cbc1a25c5"
  z3_dir="$HOME/.cache/jmodguard-ci/tools/bin"
  z3_bin="$z3_dir/z3"
  if [[ "$(uname -s)" == Linux && "$(uname -m)" == x86_64 ]]; then
    # Verify the pinned binary digest before trusting or executing a restored cache hit.
    if [[ -x "$z3_bin" ]] && echo "${z3_bin_sha256}  ${z3_bin}" | sha256sum --check --status; then
      echo "$z3_dir" >>"$GITHUB_PATH"
      export PATH="$z3_dir:$PATH"
    elif ! command -v z3 >/dev/null 2>&1 && command -v python3 >/dev/null 2>&1; then
      z3_archive="$RUNNER_TEMP/jmodguard/z3-${z3_version}.zip"
      if curl --fail --silent --show-error --location --retry 3 \
        --connect-timeout 10 --max-time 60 --retry-max-time 120 \
        "https://github.com/Z3Prover/z3/releases/download/z3-${z3_version}/z3-${z3_version}-x64-glibc-2.39.zip" \
        --output "$z3_archive"; then
        echo "${z3_archive_sha256}  ${z3_archive}" | sha256sum --check
        mkdir -p "$z3_dir"
        z3_stage="$RUNNER_TEMP/jmodguard/z3-${z3_version}.bin.$$"
        python3 -c 'import sys, zipfile; zf = zipfile.ZipFile(sys.argv[1]); open(sys.argv[3], "wb").write(zf.read(sys.argv[2]))' \
          "$z3_archive" "z3-${z3_version}-x64-glibc-2.39/bin/z3" "$z3_stage"
        echo "${z3_bin_sha256}  ${z3_stage}" | sha256sum --check
        chmod +x "$z3_stage"
        mv -f "$z3_stage" "$z3_bin"
        rm -f "$z3_archive"
        echo "$z3_dir" >>"$GITHUB_PATH"
        export PATH="$z3_dir:$PATH"
      fi
    fi
  fi
  missing_pkgs=()
  command -v z3 >/dev/null 2>&1 || missing_pkgs+=(z3)
  command -v shellcheck >/dev/null 2>&1 || missing_pkgs+=(shellcheck)
  if (( ${#missing_pkgs[@]} > 0 )); then
    sudo apt-get update -qq
    sudo apt-get install -y --no-install-recommends "${missing_pkgs[@]}"
  fi
  z3 --version
  shellcheck --version
fi
