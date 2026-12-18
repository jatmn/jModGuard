#!/usr/bin/env bash
# Shared selected GitHub Actions check groups and the full local suite.
# The remote-database job (libSQL containers) stays separate.
# Dependabot Updates dynamic workflows are not CI.
set -euo pipefail

# UTC calendar dates are YYYY-MM-DD. Expiry dates live in `.cargo/audit-expiries`.
audit_ignore_is_expired() {
  local today=$1 expiry=$2
  (
    LC_ALL=C
    [[ "$today" == "$expiry" || "$today" > "$expiry" ]]
  )
}

audit_date_is_ymd() {
  local value=$1 normalized
  [[ "$value" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || return 1
  normalized="$(TZ=UTC date -u -d "${value}T00:00:00Z" +%Y-%m-%d 2>/dev/null)" || return 1
  [[ "$normalized" == "$value" ]]
}

audit_accept_today() {
  local status=$1 raw=$2
  [[ "$status" == 0 ]] || return 1
  audit_date_is_ymd "$raw" || return 1
  printf '%s\n' "$raw"
  return 0
}

audit_read_expiries() {
  local file=$1
  local line id date seen=""
  [[ -f "$file" ]] || return 1
  while IFS= read -r line || [ -n "$line" ]; do
    line="${line%%#*}"
    line="${line#"${line%%[![:space:]]*}"}"
    line="${line%"${line##*[![:space:]]}"}"
    [ -n "$line" ] || continue
    if [[ ! "$line" =~ ^([A-Z][A-Z0-9]*(-[0-9A-Z]+)+)[[:space:]]([0-9]{4}-[0-9]{2}-[0-9]{2})$ ]]; then
      return 1
    fi
    id="${BASH_REMATCH[1]}"
    date="${BASH_REMATCH[3]}"
    audit_date_is_ymd "$date" || return 1
    case " $seen " in
      *" $id "*) return 1 ;;
    esac
    seen="${seen} ${id}"
    printf '%s %s\n' "$id" "$date"
  done <"$file"
}

audit_classify_report() {
  local report=$1 ignores_out=$2
  REPORT="$report" IGNORES_OUT="$ignores_out" node --input-type=commonjs - <<'JS'
const fs = require("fs");

const idRe = /^[A-Z][A-Z0-9]*(-[0-9A-Z]+)+$/;

let report;
try {
  report = JSON.parse(fs.readFileSync(process.env.REPORT, "utf8"));
} catch {
  process.exit(1);
}

if (!report || Array.isArray(report) || typeof report !== "object") {
  process.exit(1);
}

const vulnerabilities = report.vulnerabilities;
if (
  vulnerabilities == null ||
  Array.isArray(vulnerabilities) ||
  typeof vulnerabilities !== "object"
) {
  process.exit(1);
}

if (typeof vulnerabilities.found !== "boolean") {
  process.exit(1);
}

const count = vulnerabilities.count;
if (
  !Number.isInteger(count) ||
  count < 0
) {
  process.exit(1);
}

if (!Array.isArray(vulnerabilities.list)) {
  process.exit(1);
}

for (const entry of vulnerabilities.list) {
  const advId = entry.advisory?.id;
  const pkg = entry.package;
  if (!advId || !pkg?.name || !pkg?.version) {
    process.exit(1);
  }
  console.error(`ci-preflight: advisory ${advId} ${pkg.name} ${pkg.version}`);
}

const ignoreSetting = report.settings?.ignore;
const ignores = ignoreSetting == null ? [] : ignoreSetting;
if (!Array.isArray(ignores)) {
  process.exit(1);
}

const seen = new Set();
for (const id of ignores) {
  if (typeof id !== "string" || !idRe.test(id)) {
    process.exit(1);
  }
  if (seen.has(id)) {
    process.exit(1);
  }
  seen.add(id);
}

fs.writeFileSync(process.env.IGNORES_OUT, ignores.join("\n") + (ignores.length ? "\n" : ""), "utf8");

const warnings = report.warnings || {};
for (const kind of ["yanked", "unmaintained"]) {
  for (const entry of warnings[kind] || []) {
    const pkg = entry.package;
    if (!pkg?.name || !pkg?.version) {
      process.exit(1);
    }
    const adv = entry.advisory?.id;
    if (adv) {
      console.error(
        `ci-preflight: warning ${kind} ${pkg.name} ${pkg.version} ${adv}`
      );
    } else {
      console.error(
        `ci-preflight: warning ${kind} ${pkg.name} ${pkg.version}`
      );
    }
  }
}

if (!vulnerabilities.found && count === 0) {
  process.stdout.write("-1");
} else {
  process.stdout.write(String(count));
}
JS
}

decide_audit_report() {
  local report=$1 expiries=$2 audit_rc=$3 today_rc=$4 today_raw=$5 fail_closed=$6
  local ignores_tmp expiries_tmp count classify_rc
  local -A expiry_map=()
  local id date line ignore_count=0 expiry_count=0 expired=0 restore_errexit=0
  ignores_tmp="$(mktemp)"
  expiries_tmp="$(mktemp)"
  case "$-" in
    *e*) restore_errexit=1 ;;
  esac
  set +e
  dar_fin() {
    if [ "$restore_errexit" -eq 1 ]; then
      set -e
    fi
  }
  count="$(audit_classify_report "$report" "$ignores_tmp")"
  classify_rc=$?
  if [ "$classify_rc" -ne 0 ]; then
    rm -f "$ignores_tmp" "$expiries_tmp"
    echo 'ci-preflight: cargo audit failed to run (operational error)' >&2
    dar_fin
    return 1
  fi

  # The parser prints valid lines before it returns 1. A process substitution
  # would keep that prefix and hide the failure, so keep the exit status.
  if ! audit_read_expiries "$expiries" >"$expiries_tmp"; then
    rm -f "$ignores_tmp" "$expiries_tmp"
    echo 'ci-preflight: cargo audit expiry file is invalid' >&2
    dar_fin
    return 1
  fi
  while IFS= read -r line || [ -n "$line" ]; do
    [ -n "$line" ] || continue
    id="${line%% *}"
    date="${line#* }"
    expiry_map["$id"]="$date"
    expiry_count=$((expiry_count + 1))
  done <"$expiries_tmp"
  rm -f "$expiries_tmp"

  while IFS= read -r id || [ -n "$id" ]; do
    [ -n "$id" ] || continue
    ignore_count=$((ignore_count + 1))
    date="${expiry_map[$id]:-}"
    if [ -z "$date" ]; then
      rm -f "$ignores_tmp"
      echo "ci-preflight: cargo audit ignore ${id} has no expiry in .cargo/audit-expiries" >&2
      dar_fin
      return 1
    fi
  done <"$ignores_tmp"

  for id in "${!expiry_map[@]}"; do
    if ! grep -Fxq "$id" "$ignores_tmp" 2>/dev/null; then
      rm -f "$ignores_tmp"
      echo "ci-preflight: cargo audit expiry ${id} is not ignored" >&2
      dar_fin
      return 1
    fi
  done

  if [ "$ignore_count" -gt 0 ] || [ "$expiry_count" -gt 0 ]; then
    if [ "$today_rc" -ne 0 ] || ! audit_date_is_ymd "$today_raw"; then
      rm -f "$ignores_tmp"
      echo 'ci-preflight: cargo audit exception expiry date is unavailable' >&2
      dar_fin
      return 1
    fi
    while IFS= read -r id || [ -n "$id" ]; do
      [ -n "$id" ] || continue
      date="${expiry_map[$id]}"
      if [ "$id" = RUSTSEC-2026-0258 ]; then
        echo "ci-preflight: advisory ${id} ignored (expires ${date}; see #349)" >&2
        if audit_ignore_is_expired "$today_raw" "$date"; then
          echo "ci-preflight: cargo audit exception ${id} expired on ${date}; see #349; re-review the exception" >&2
          expired=1
        fi
      else
        echo "ci-preflight: advisory ${id} ignored (expires ${date})" >&2
        if audit_ignore_is_expired "$today_raw" "$date"; then
          echo "ci-preflight: cargo audit exception ${id} expired on ${date}; re-review the exception" >&2
          expired=1
        fi
      fi
    done <"$ignores_tmp"
    if [ "$expired" -eq 1 ]; then
      rm -f "$ignores_tmp"
      dar_fin
      return 1
    fi
  fi

  rm -f "$ignores_tmp"

  if [ "$count" = -1 ]; then
    if [ "$audit_rc" -eq 0 ]; then
      dar_fin
      return 0
    fi
    echo 'ci-preflight: cargo audit failed to run (unexpected exit 1 without advisories)' >&2
    dar_fin
    return 1
  fi

  if [ "$fail_closed" = 1 ]; then
    echo "ci-preflight: cargo audit failed closed (scheduled CI; ${count} advisories)" >&2
    dar_fin
    return 1
  fi

  echo "ci-preflight: cargo audit reported ${count} advisories; pull requests and ordinary main pushes do not fail the supply-chain check" >&2
  dar_fin
  return 0
}

if [ "${1:-}" = "--audit-expiry-self-check" ]; then
  fail() { echo "ci-preflight: audit expiry self-check: $*" >&2; exit 1; }
  self_root="$(cd "$(dirname "$0")/.." && pwd)"
  real_expiries="${self_root}/.cargo/audit-expiries"

  audit_ignore_is_expired 2024-05-01 2024-05-02 && fail "2024-05-01 must stay valid before 2024-05-02"
  audit_ignore_is_expired 2024-05-02 2024-05-02 || fail "2024-05-02 must expire on 2024-05-02"
  audit_ignore_is_expired 2024-05-03 2024-05-02 || fail "2024-05-03 must expire after 2024-05-02"

  audit_accept_today 1 2024-05-02 >/dev/null 2>&1 && fail "audit_accept_today must fail for status 1"
  audit_accept_today 0 not-a-date >/dev/null 2>&1 && fail "audit_accept_today must fail for not-a-date"
  audit_accept_today 0 2027-13-40 >/dev/null 2>&1 && fail "audit_accept_today must fail for 2027-13-40"
  out="$(audit_accept_today 0 2024-05-02)" || fail "audit_accept_today must accept 2024-05-02"
  [ "$out" = 2024-05-02 ] || fail "audit_accept_today must echo 2024-05-02"

  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' EXIT

  write_report() {
    printf '%s' "$1" >"$tmp/report.json"
  }

  decide_expect() {
    local expect_rc=$1
    local report_json=$2 expiries_file=$3 audit_rc=$4 today_rc=$5 today_raw=$6 fail_closed=$7
    local rc
    write_report "$report_json"
    : >"$tmp/decide.err"
    set +e
    decide_audit_report "$tmp/report.json" "$expiries_file" "$audit_rc" "$today_rc" "$today_raw" "$fail_closed" 2>"$tmp/decide.err"
    rc=$?
    set -e
    if [ "$rc" -ne "$expect_rc" ]; then
      cat "$tmp/decide.err" >&2
      fail "decide_audit_report expected rc ${expect_rc}, got ${rc}"
    fi
  }

  printf '\n' >"$tmp/empty-expiries"

  decide_expect 1 '{' "$tmp/empty-expiries" 0 0 2024-05-02 0
  grep -Fq 'operational error' "$tmp/decide.err" || fail 'malformed JSON must print operational error'

  decide_expect 1 '{}' "$tmp/empty-expiries" 0 0 2024-05-02 0
  grep -Fq 'operational error' "$tmp/decide.err" || fail 'missing vulnerabilities must print operational error'

  decide_expect 1 '{"vulnerabilities":null}' "$tmp/empty-expiries" 0 0 2024-05-02 0
  grep -Fq 'operational error' "$tmp/decide.err" || fail 'null vulnerabilities must print operational error'

  decide_expect 1 '{"vulnerabilities":[]}' "$tmp/empty-expiries" 0 0 2024-05-02 0
  grep -Fq 'operational error' "$tmp/decide.err" || fail 'array vulnerabilities must print operational error'

  decide_expect 0 '{"vulnerabilities":{"found":false,"count":0,"list":[]}}' "$tmp/empty-expiries" 0 0 2024-05-02 0
  decide_expect 0 '{"vulnerabilities":{"found":false,"count":0,"list":[]}}' "$tmp/empty-expiries" 0 0 2024-05-02 1

  one_adv='{"vulnerabilities":{"found":true,"count":1,"list":[{"advisory":{"id":"RUSTSEC-2020-0001"},"package":{"name":"crate","version":"1.0.0"}}]},"settings":{"ignore":[]}}'
  decide_expect 0 "$one_adv" "$tmp/empty-expiries" 0 0 2024-05-02 0
  grep -Fq 'pull requests and ordinary main pushes do not fail' "$tmp/decide.err" || fail 'one advisory fail-open must print PR sentence'
  decide_expect 1 "$one_adv" "$tmp/empty-expiries" 0 0 2024-05-02 1
  grep -Fq 'failed closed' "$tmp/decide.err" || fail 'one advisory fail-closed must print failed closed'

  decide_expect 1 '{"vulnerabilities":{"found":false,"count":0,"list":[]}}' "$tmp/empty-expiries" 1 0 2024-05-02 0
  grep -Fq 'unexpected exit 1 without advisories' "$tmp/decide.err" || fail 'exit 1 empty report must print unexpected exit 1'

  printf 'RUSTSEC-2026-0001 2099-01-01\n' >"$tmp/partial-expiries"
  two_ignore='{"vulnerabilities":{"found":false,"count":0,"list":[]},"settings":{"ignore":["RUSTSEC-2026-0001","RUSTSEC-2026-0002"]}}'
  decide_expect 1 "$two_ignore" "$tmp/partial-expiries" 0 0 2024-05-02 0
  grep -Fq 'RUSTSEC-2026-0002' "$tmp/decide.err" || fail 'missing expiry must name RUSTSEC-2026-0002'
  grep -Fq 'has no expiry' "$tmp/decide.err" || fail 'missing expiry must print has no expiry'

  printf 'RUSTSEC-2026-9999 2099-01-01\n' >"$tmp/orphan-expiry"
  no_ignore='{"vulnerabilities":{"found":false,"count":0,"list":[]},"settings":{"ignore":[]}}'
  decide_expect 1 "$no_ignore" "$tmp/orphan-expiry" 0 0 2024-05-02 0
  grep -Fq 'is not ignored' "$tmp/decide.err" || fail 'orphan expiry must print is not ignored'

  printf 'RUSTSEC-2026-0001 2099-06-01\nRUSTSEC-2026-0002 2099-12-01\n' >"$tmp/two-future"
  two_ignore_ok='{"vulnerabilities":{"found":false,"count":0,"list":[]},"settings":{"ignore":["RUSTSEC-2026-0001","RUSTSEC-2026-0002"]}}'
  decide_expect 0 "$two_ignore_ok" "$tmp/two-future" 0 0 2024-05-02 0
  grep -Fq 'RUSTSEC-2026-0001 ignored (expires 2099-06-01)' "$tmp/decide.err" || fail 'two future: first ignore line'
  grep -Fq 'RUSTSEC-2026-0002 ignored (expires 2099-12-01)' "$tmp/decide.err" || fail 'two future: second ignore line'

  printf 'RUSTSEC-2026-0001 2024-05-01\nRUSTSEC-2026-0002 2099-12-01\n' >"$tmp/today-expire"
  decide_expect 1 "$two_ignore_ok" "$tmp/today-expire" 0 0 2024-05-01 0
  grep -Fq 'expired on' "$tmp/decide.err" || fail 'today equal earlier expiry must print expired on'
  grep -Fq 'RUSTSEC-2026-0001' "$tmp/decide.err" || fail 'today equal earlier expiry must name id'
  grep -Fq '2024-05-01' "$tmp/decide.err" || fail 'today equal earlier expiry must name date'

  printf 'RUSTSEC-2026-0001 2024-05-01\nRUSTSEC-2026-0002 2024-05-02\n' >"$tmp/both-expired"
  decide_expect 1 "$two_ignore_ok" "$tmp/both-expired" 0 0 2024-05-02 0
  grep -Fq 'exception RUSTSEC-2026-0001 expired on 2024-05-01' "$tmp/decide.err" || fail 'both expired must name the first id'
  grep -Fq 'exception RUSTSEC-2026-0002 expired on 2024-05-02' "$tmp/decide.err" || fail 'both expired must name the second id'

  # Pullfrog repro: a valid prefix must not survive a later parser failure.
  rustsec_only='{"vulnerabilities":{"found":false,"count":0,"list":[]},"settings":{"ignore":["RUSTSEC-2026-0258"]}}'
  printf '%s\n' 'RUSTSEC-2026-0258 2027-01-15' 'RUSTSEC-2026-0258 2026-01-15' >"$tmp/dup-expiries"
  decide_expect 1 "$rustsec_only" "$tmp/dup-expiries" 0 0 2026-10-17 0
  grep -Fq 'expiry file is invalid' "$tmp/decide.err" || fail 'duplicate expiry id must print expiry file is invalid when fail-open'
  decide_expect 1 "$rustsec_only" "$tmp/dup-expiries" 0 0 2026-10-17 1
  grep -Fq 'expiry file is invalid' "$tmp/decide.err" || fail 'duplicate expiry id must print expiry file is invalid when fail-closed'
  printf '%s\n' 'RUSTSEC-2026-0258 2027-01-15' 'INVALID-LINE' >"$tmp/malformed-expiries"
  decide_expect 1 "$rustsec_only" "$tmp/malformed-expiries" 0 0 2026-10-17 0
  grep -Fq 'expiry file is invalid' "$tmp/decide.err" || fail 'malformed expiry line must print expiry file is invalid when fail-open'
  decide_expect 1 "$rustsec_only" "$tmp/malformed-expiries" 0 0 2026-10-17 1
  grep -Fq 'expiry file is invalid' "$tmp/decide.err" || fail 'malformed expiry line must print expiry file is invalid when fail-closed'
  printf '%s\n' 'RUSTSEC-2026-0258 2027-01-15' 'RUSTSEC-2026-0002 2026-13-40' >"$tmp/bad-date-expiries"
  decide_expect 1 "$rustsec_only" "$tmp/bad-date-expiries" 0 0 2026-10-17 0
  grep -Fq 'expiry file is invalid' "$tmp/decide.err" || fail 'invalid expiry date must print expiry file is invalid when fail-open'
  decide_expect 1 "$rustsec_only" "$tmp/bad-date-expiries" 0 0 2026-10-17 1
  grep -Fq 'expiry file is invalid' "$tmp/decide.err" || fail 'invalid expiry date must print expiry file is invalid when fail-closed'

  printf 'RUSTSEC-2026-0001 2099-01-01\n' >"$tmp/one-future"
  one_ignore='{"vulnerabilities":{"found":false,"count":0,"list":[]},"settings":{"ignore":["RUSTSEC-2026-0001"]}}'
  decide_expect 1 "$one_ignore" "$tmp/one-future" 0 1 '' 0
  grep -Fq 'expiry date is unavailable' "$tmp/decide.err" || fail 'today_rc 1 must print expiry date is unavailable'
  decide_expect 1 "$one_ignore" "$tmp/one-future" 0 0 'yesterday' 0
  grep -Fq 'expiry date is unavailable' "$tmp/decide.err" || fail 'non-calendar today must print expiry date is unavailable'

  decide_expect 0 '{"vulnerabilities":{"found":false,"count":0,"list":[]}}' "$tmp/empty-expiries" 0 1 '' 0

  rustsec_expiry="$(awk '/^RUSTSEC-2026-0258 / {print $2; exit}' "$real_expiries")"
  [ -n "$rustsec_expiry" ] || fail 'real audit-expiries must list RUSTSEC-2026-0258'
  data_lines="$(grep -cE '^RUSTSEC-' "$real_expiries" || true)"
  [ "$data_lines" = 1 ] || fail 'audit-expiries must contain exactly one advisory line'
  grep -F "$rustsec_expiry" "$self_root/docs/CI.md" >/dev/null || fail 'docs/CI.md must document the enforced expiry'
  grep -F "$rustsec_expiry" "$self_root/.cargo/audit.toml" >/dev/null || fail 'audit.toml must document the enforced expiry'
  day_before="$(TZ=UTC date -u -d "${rustsec_expiry}T00:00:00Z - 1 day" +%Y-%m-%d)"
  rustsec_ok='{"vulnerabilities":{"found":false,"count":0,"list":[]},"settings":{"ignore":["RUSTSEC-2026-0258"]}}'
  decide_expect 0 "$rustsec_ok" "$real_expiries" 0 0 "$day_before" 0
  grep -Fq "ignored (expires ${rustsec_expiry}; see #349)" "$tmp/decide.err" || fail 'documented date: day before must print ignored with see #349'
  decide_expect 1 "$rustsec_ok" "$real_expiries" 0 0 "$rustsec_expiry" 0
  grep -Fq "expired on ${rustsec_expiry}; see #349; re-review the exception" "$tmp/decide.err" || fail 'documented date: expiry day must print expired with see #349'

  write_report '{"vulnerabilities":{"found":false,"count":0,"list":[]}}'
  set -e
  decide_audit_report "$tmp/report.json" "$tmp/empty-expiries" 0 0 2024-05-02 0
  case $- in
    *e*) ;;
    *) fail 'decide_audit_report disabled errexit on success' ;;
  esac
  set +e
  decide_audit_report "$tmp/report.json" "$tmp/missing-expiries" 0 0 2024-05-02 0 2>"$tmp/decide.err"
  errexit_rc=$?
  set -e
  [ "$errexit_rc" -ne 0 ] || fail 'missing expiry file must fail'
  grep -Fq 'expiry file is invalid' "$tmp/decide.err" || fail 'missing expiry file must print expiry file is invalid'
  case $- in
    *e*) ;;
    *) fail 'decide_audit_report left errexit disabled after failure' ;;
  esac

  echo "ci-preflight: audit expiry self-check passed"
  exit 0
fi

root="$(git rev-parse --show-toplevel)"
cd "$root"

# These gates never attach a debugger. Debug info multiplies compiler memory and
# link I/O across the test binaries until a 16 GB machine stalls on the build.
# GitHub Actions sets the same values; an explicit caller setting still wins.
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
export CARGO_PROFILE_TEST_DEBUG="${CARGO_PROFILE_TEST_DEBUG:-0}"

if [ -z "${JMODGUARD_CI_PREFIX:-}" ]; then
  if [ -n "${HOME:-}" ]; then
    JMODGUARD_CI_PREFIX="$HOME/.cache/jmodguard-ci"
  else
    JMODGUARD_CI_PREFIX=/opt/jmodguard-ci
  fi
fi
# shellcheck source=scripts/ci-ensure-cargo-tool.sh
source "$root/scripts/ci-ensure-cargo-tool.sh"
# shellcheck source=scripts/ci-run-timed-cargo-test.sh
source "$root/scripts/ci-run-timed-cargo-test.sh"

usage() {
  cat <<'EOF'
Usage: bash scripts/ci-preflight.sh [--base <git-revision>] [--affected | --only <group>]...

Run the CI gates locally or on an ephemeral GitHub-hosted Linux runner.
--affected runs the groups GitHub Actions selects for this checkout's changes
since the base, including uncommitted and untracked files, and the full suite
when the change needs it. With neither flag, run the full suite.
GitHub Actions groups affected checks into jobs. Known groups: contracts,
frontend, fmt, dylint, api-clippy, api-embed-clippy, api-test, api-no-default,
api-build, bot-clippy, bot-test, bot-build, runtime-clippy, runtime,
updater-clippy, updater, core-clippy, core, integration-clippy, integration,
boundaries, publish-tests, bootstrap, pullfrog, runner-tests, supply-chain.
By default the whitespace diff base is origin/main. Pass --base origin/<branch>
for a PR whose base is not main. Scheduled builds set
JMODGUARD_AUDIT_FAIL_CLOSED=1 so cargo-audit fails the job.
EOF
}

base_ref="${JMODGUARD_PREFLIGHT_BASE:-origin/main}"
only_names=""
affected=0
known_only="contracts frontend fmt dylint api-clippy api-embed-clippy api-test api-no-default api-build bot-clippy bot-test bot-build runtime-clippy runtime updater-clippy updater core-clippy core integration-clippy integration boundaries publish-tests bootstrap pullfrog runner-tests supply-chain"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --base)
      [ "$#" -ge 2 ] || { usage >&2; exit 2; }
      base_ref="$2"
      shift 2
      ;;
    --only)
      [ "$#" -ge 2 ] || { usage >&2; exit 2; }
      case " ${known_only} " in
        *" $2 "*) ;;
        *) echo "ci-preflight: unknown --only group: $2" >&2; exit 2 ;;
      esac
      only_names="${only_names} $2"
      shift 2
      ;;
    --affected)
      affected=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      exit 2
      ;;
  esac
done
export JMODGUARD_PREFLIGHT_BASE="$base_ref"

if [ "$affected" -eq 1 ]; then
  if [ -n "$only_names" ]; then
    echo 'ci-preflight: --affected selects the groups; do not combine it with --only' >&2
    exit 2
  fi
  if ! affected_base="$(git merge-base "$base_ref" HEAD)"; then
    echo "ci-preflight: --affected cannot find base $base_ref; fetch it or pass --base <git-revision>" >&2
    exit 2
  fi
  # Everything this checkout changed since it left the base: commits, staged
  # and unstaged edits, and untracked files. Renames count as delete + add.
  affected_list="$(mktemp)"
  git diff --no-renames --name-only -z "$affected_base" >"$affected_list"
  git ls-files --others --exclude-standard -z >>"$affected_list"
  mapfile -d '' -t affected_paths <"$affected_list"
  rm -f "$affected_list"
  affected_groups=contracts
  if [ "${#affected_paths[@]}" -gt 0 ]; then
    affected_groups="$(bash scripts/select-checks.sh plan --files -- "${affected_paths[@]}" | tr '\n' ' ')"
  fi
  # A plan with every group is the full suite; api-clippy stands in for
  # api-embed-clippy, and integration builds both service binaries.
  affected_full=1
  for group in $known_only; do
    case " $affected_groups " in
      *" $group "*) only_names="${only_names} $group" ;;
      *)
        case "$group" in
          api-embed-clippy|api-build|bot-build) ;;
          *) affected_full=0 ;;
        esac
        ;;
    esac
  done
  if [ "$affected_full" -eq 1 ]; then
    echo 'ci-preflight: affected: every group; running the full suite'
    only_names=""
  else
    echo "ci-preflight: affected groups:${only_names}"
  fi
  case " $affected_groups " in
    *" remote-database "*)
      echo 'ci-preflight: remote-database is also affected; GitHub Actions runs it, or run bash scripts/ci-remote-database.sh (needs Docker)' ;;
  esac
fi

should_run() {
  if [ -z "${only_names}" ]; then
    return 0
  fi
  case " ${only_names} " in
    *" $1 "*) return 0 ;;
    *) return 1 ;;
  esac
}

if (should_run frontend || should_run contracts || should_run pullfrog) && ! command -v setsid >/dev/null 2>&1; then
  echo 'ci-preflight: Node tests require setsid (install util-linux)' >&2
  exit 1
fi

# Each Node test file runs in its own session with a wall-clock limit
# and a JS heap cap. The CLI default per-test timeout depends on the Node major.
# shellcheck source=scripts/ci-frontend-node-timeout.sh
source "$root/scripts/ci-frontend-node-timeout.sh"
# Activate the secondary reporter only inside the frontend group.
frontend_mode=""
run_node_test() {
  local file=$1
  local node_major shards=1
  local -a test_args=(--test) shard_specs=()
  if node_major="$(env NODE_OPTIONS= node -p 'process.versions.node.split(".")[0]' 2>/dev/null)" \
    && [[ "$node_major" =~ ^[1-9][0-9]*$ ]] && (( node_major >= frontend_node_test_timeout_min_major )); then
    test_args+=(--test-timeout=60000)
  fi
  if [ -n "$frontend_mode" ]; then
    test_args+=(--test-reporter=tap --test-reporter-destination=stdout
      --test-reporter=./scripts/ci-slow-tests.mjs --test-reporter-destination=stderr)
  fi
  if [ "$file" = scripts/frontend-state-test.mjs ]; then
    if [ -n "${JMODGUARD_FRONTEND_STATE_SHARD_LIST:-}" ]; then
      local raw_spec idx total
      IFS=',' read -r -a shard_specs <<<"${JMODGUARD_FRONTEND_STATE_SHARD_LIST}"
      if [ "${#shard_specs[@]}" -eq 0 ]; then
        echo "ci-preflight: invalid JMODGUARD_FRONTEND_STATE_SHARD_LIST=${JMODGUARD_FRONTEND_STATE_SHARD_LIST}" >&2
        return 2
      fi
      for raw_spec in "${shard_specs[@]}"; do
        if [[ ! "$raw_spec" =~ ^([1-9][0-9]*)/([1-9][0-9]*)$ ]]; then
          echo "ci-preflight: invalid JMODGUARD_FRONTEND_STATE_SHARD_LIST=${JMODGUARD_FRONTEND_STATE_SHARD_LIST}" >&2
          return 2
        fi
        idx="${BASH_REMATCH[1]}"
        total="${BASH_REMATCH[2]}"
        if (( idx > total )); then
          echo "ci-preflight: invalid JMODGUARD_FRONTEND_STATE_SHARD_LIST=${JMODGUARD_FRONTEND_STATE_SHARD_LIST}" >&2
          return 2
        fi
      done
    elif [ -n "${JMODGUARD_FRONTEND_STATE_SHARDS:-}" ]; then
      if [[ "${JMODGUARD_FRONTEND_STATE_SHARDS}" =~ ^[1-9][0-9]*$ ]]; then
        shards="${JMODGUARD_FRONTEND_STATE_SHARDS}"
      else
        echo "ci-preflight: invalid JMODGUARD_FRONTEND_STATE_SHARDS=${JMODGUARD_FRONTEND_STATE_SHARDS}" >&2
        return 2
      fi
    elif [ "${GITHUB_ACTIONS:-}" = true ] && [[ "${node_major:-}" =~ ^[1-9][0-9]*$ ]] && (( node_major >= 20 )); then
      local cpus
      cpus="$(nproc 2>/dev/null || echo 1)"
      if [[ "$cpus" =~ ^[1-9][0-9]*$ ]] && (( cpus >= 4 )); then
        shards=4
      elif [[ "$cpus" =~ ^[1-9][0-9]*$ ]] && (( cpus >= 2 )); then
        shards="$cpus"
      fi
    fi
    if [ "${#shard_specs[@]}" -eq 0 ] && (( shards > 1 )); then
      local shard
      for (( shard = 1; shard <= shards; shard++ )); do
        shard_specs+=("${shard}/${shards}")
      done
    fi
  fi
  if [ "${#shard_specs[@]}" -gt 0 ]; then
    local shard_dir spec rc=0 shard_rc i=0
    local -a pids=() logs=()
    shard_dir="$(mktemp -d)"
    for spec in "${shard_specs[@]}"; do
      i=$((i + 1))
      printf 'ci-preflight: JMODGUARD_TEST_SHARD=%s node' "$spec"
      printf ' %q' "${test_args[@]}" "$file"
      printf '\n'
      logs+=("$shard_dir/shard-${i}.log")
      (
        JMODGUARD_TEST_TIMEOUT_SEC=600 run_with_test_timeout "${file} [${spec}]" \
          env JMODGUARD_TEST_SHARD="${spec}" \
          NODE_OPTIONS="${NODE_OPTIONS:+$NODE_OPTIONS }--max-old-space-size=2048" \
          node "${test_args[@]}" "$file"
      ) >"$shard_dir/shard-${i}.log" 2>&1 &
      pids+=("$!")
    done
    i=0
    for spec in "${shard_specs[@]}"; do
      shard_rc=0
      wait "${pids[$i]}" || shard_rc=$?
      echo "ci-preflight: --- ${file} shard ${spec} (exit ${shard_rc}) ---"
      cat "${logs[$i]}"
      if [ "$shard_rc" -ne 0 ]; then
        rc="$shard_rc"
      fi
      i=$((i + 1))
    done
    rm -rf "$shard_dir"
    return "$rc"
  fi
  printf 'ci-preflight: node'
  printf ' %q' "${test_args[@]}" "$file"
  printf '\n'
  JMODGUARD_TEST_TIMEOUT_SEC=600 run_with_test_timeout "$file" \
    env NODE_OPTIONS="${NODE_OPTIONS:+$NODE_OPTIONS }--max-old-space-size=2048" \
    node "${test_args[@]}" "$file"
}

if should_run contracts; then
  node scripts/ci-workflow-test.mjs
  run_node_test scripts/check-test-flakes.test.mjs || exit $?
  node scripts/check-test-flakes.mjs contracts
  node tools/agent-evals/run.mjs
  run_node_test tools/agent-evals/run.test.mjs || exit $?
fi

if should_run contracts; then
for hook in pre-commit pre-push; do
  hook_path="$root/.githooks/$hook"
  if [ ! -f "$hook_path" ]; then
    continue
  fi
  if [ ! -x "$hook_path" ]; then
    echo "ci-preflight: .githooks/$hook must be executable (git skips non-executable hooks)" >&2
    exit 1
  fi
done
fi

require_command() {
  local command="$1"
  local install="$2"
  if ! command -v "$command" >/dev/null 2>&1; then
    echo "ci-preflight: missing $command; install it with: $install" >&2
    exit 2
  fi
}

if should_run fmt; then
  require_command rustfmt 'rustup component add rustfmt'
fi

run_timed_cargo_test() {
  if [ "${1:-}" != cargo ] || [ "${2:-}" != test ]; then
    echo 'ci-preflight: run_timed_cargo_test expects cargo test' >&2
    exit 1
  fi
  shift 2

  local cargo_args=()
  local harness=()
  local past_dd=0 arg
  for arg in "$@"; do
    if [ "$past_dd" -eq 1 ]; then
      harness+=("$arg")
      continue
    fi
    if [ "$arg" = -- ]; then
      past_dd=1
      continue
    fi
    cargo_args+=("$arg")
  done

  local nextest_help nextest_ok=0 cfg
  if command -v cargo-nextest >/dev/null 2>&1; then
    nextest_help="$(cargo nextest run --help 2>&1 || true)"
    # Match in the shell: piping the multi-KB help into grep -q can end in
    # SIGPIPE (141) under pipefail, which would look like a missing option.
    if [[ "$nextest_help" == *--config-file* ]]; then
      nextest_ok=1
    fi
  fi

  local can_nextest=0
  if [ "$nextest_ok" -eq 1 ]; then
    local bad_harness=0 h locked=0 workspace=0 has_pkg=0
    for h in "${harness[@]}"; do
      case "$h" in
        --include-ignored|--ignored|--nocapture) ;;
        *) bad_harness=1 ;;
      esac
    done
    if [ "$bad_harness" -eq 0 ]; then
      local i=0 need_val=0
      while [ "$i" -lt "${#cargo_args[@]}" ]; do
        arg="${cargo_args[$i]}"
        if [ "$need_val" -eq 1 ]; then
          need_val=0
          i=$((i + 1))
          continue
        fi
        case "$arg" in
          --locked) locked=1 ;;
          --workspace) workspace=1 ;;
          --no-default-features|--lib|--tests) ;;
          -p|--test)
            need_val=1
            [ "$arg" = -p ] && has_pkg=1
            ;;
          *)
            bad_harness=1
            ;;
        esac
        i=$((i + 1))
      done
      [ "$need_val" -eq 1 ] && bad_harness=1
      if [ "$bad_harness" -eq 0 ] && [ "$locked" -eq 1 ] && { [ "$workspace" -eq 1 ] || [ "$has_pkg" -eq 1 ]; }; then
        can_nextest=1
      fi
    fi
  fi

    local nextest_partition="${JMODGUARD_NEXTEST_PARTITION:-}"
    if [ -n "$nextest_partition" ]; then
      if [[ ! "$nextest_partition" =~ ^hash:([1-9][0-9]*)/([1-9][0-9]*)$ ]] \
        || (( BASH_REMATCH[1] > BASH_REMATCH[2] )); then
        echo "ci-preflight: invalid JMODGUARD_NEXTEST_PARTITION=${nextest_partition}" >&2
        return 2
      fi
      if [ "$can_nextest" -ne 1 ]; then
        echo 'ci-preflight: JMODGUARD_NEXTEST_PARTITION requires cargo-nextest' >&2
        return 2
      fi
    fi

  if [ "$can_nextest" -eq 1 ]; then
    local nextest_args=(nextest run --locked --profile default)
    local tmp_cfg=""
    if [ -f "$root/.config/nextest.toml" ]; then
      cfg="$root/.config/nextest.toml"
    else
      tmp_cfg="$(mktemp)"
      cfg="$tmp_cfg"
      cat >"$cfg" <<'EOF'
[profile.default.slow-timeout]
period = "60s"
terminate-after = 3
EOF
    fi
    # The slow cases wait on timers, leases and deadlines, not the CPU: they
    # take the same time at any concurrency, so two per core finishes sooner.
    nextest_args+=(--config-file "$cfg" --failure-output immediate
      --test-threads "${NEXTEST_TEST_THREADS:-$(($(nproc) * 2))}")
    if [ -n "$nextest_partition" ]; then
      nextest_args+=(--partition "$nextest_partition")
    fi
    local i=0
    while [ "$i" -lt "${#cargo_args[@]}" ]; do
      arg="${cargo_args[$i]}"
      case "$arg" in
        --locked) ;;
        --workspace) nextest_args+=(--workspace) ;;
        --no-default-features) nextest_args+=(--no-default-features) ;;
        -p)
          i=$((i + 1))
          nextest_args+=(-p "${cargo_args[$i]}")
          ;;
        --lib) nextest_args+=(--lib) ;;
        --tests) nextest_args+=(--tests) ;;
        --test)
          i=$((i + 1))
          nextest_args+=(--test "${cargo_args[$i]}")
          ;;
        *) nextest_args+=("$arg") ;;
      esac
      i=$((i + 1))
    done
    local h
    for h in "${harness[@]}"; do
      case "$h" in
        --include-ignored)
          if [[ "$nextest_help" == *--run-ignored* ]]; then
            nextest_args+=(--run-ignored all)
          else
            can_nextest=0
          fi
          ;;
        --nocapture)
          if [[ "$nextest_help" == *--no-capture* ]]; then
            nextest_args+=(--no-capture)
          else
            can_nextest=0
          fi
          ;;
        --ignored) can_nextest=0 ;;
      esac
    done
    if [ "$can_nextest" -eq 1 ]; then
      echo 'ci-preflight: per-test timeout via cargo-nextest slow-timeout period 60s terminate-after 3; doctests use GNU timeout 180s'
      set +e
      cargo "${nextest_args[@]}"
      local nextest_rc=$?
      set -e
      rm -f "$tmp_cfg"
      [ "$nextest_rc" -eq 0 ] || return "$nextest_rc"
      if [ "${JMODGUARD_SKIP_DOCTESTS:-0}" = 1 ]; then
        return 0
      fi
      run_timed_cargo_test_doctests "${cargo_args[@]}"
      return $?
    fi
    rm -f "$tmp_cfg"
    if [ -n "$nextest_partition" ]; then
      echo 'ci-preflight: JMODGUARD_NEXTEST_PARTITION requires a nextest-compatible cargo test invocation' >&2
      return 2
    fi
    echo 'ci-preflight: cargo-nextest cannot express this cargo test command; using GNU timeout per test'
  fi

  if ! command -v timeout >/dev/null 2>&1; then
    echo 'ci-preflight: GNU timeout is not installed; running without a per-test timeout'
    if [ "${#harness[@]}" -gt 0 ]; then
      cargo test "${cargo_args[@]}" -- "${harness[@]}"
    else
      cargo test "${cargo_args[@]}"
    fi
    return $?
  fi

  echo 'ci-preflight: per-test timeout 180s via GNU timeout'
  run_timed_cargo_test_gnu "${cargo_args[@]}" -- "${harness[@]}"
}

# cargo-audit uses exit 1 for both advisory reports and some operational
# failures (for example advisory DB fetch/load). Classify from JSON stdout and
# stderr instead of trusting exit 1 alone.
run_cargo_audit_gate() {
  local audit_out audit_err audit_rc today_raw today_rc fail_closed decide_rc
  audit_out="$(mktemp)"
  audit_err="$(mktemp)"
  set +e
  cargo audit --format json >"$audit_out" 2>"$audit_err"
  audit_rc=$?
  set -e
  if [ -s "$audit_err" ]; then
    cat "$audit_err" >&2
  fi

  if [ "$audit_rc" -eq 2 ]; then
    echo "ci-preflight: cargo audit failed to run (exit ${audit_rc})" >&2
    rm -f "$audit_out" "$audit_err"
    return 1
  fi

  if [ "$audit_rc" -ne 0 ] && [ "$audit_rc" -ne 1 ]; then
    echo "ci-preflight: cargo audit failed to run (exit ${audit_rc})" >&2
    rm -f "$audit_out" "$audit_err"
    return 1
  fi

  if [ "$audit_rc" -eq 1 ]; then
    if grep -qE '^error:' "$audit_err" || [ ! -s "$audit_out" ]; then
      echo 'ci-preflight: cargo audit failed to run (operational error)' >&2
      rm -f "$audit_out" "$audit_err"
      return 1
    fi
  fi

  today_raw=""
  today_rc=1
  if today_raw="$(date -u +%Y-%m-%d 2>/dev/null)"; then
    today_rc=0
  fi

  fail_closed=0
  if [ "${JMODGUARD_AUDIT_FAIL_CLOSED:-}" = "1" ]; then
    fail_closed=1
  fi

  set +e
  decide_audit_report "$audit_out" "$root/.cargo/audit-expiries" "$audit_rc" "$today_rc" "$today_raw" "$fail_closed"
  decide_rc=$?
  set -e
  rm -f "$audit_out" "$audit_err"
  return "$decide_rc"
}

whitespace_check() {
  local merge_base
  if [[ "${JMODGUARD_DIFF_BASE:-}" =~ ^[0-9a-f]{40}$ && "${JMODGUARD_DIFF_HEAD:-}" =~ ^[0-9a-f]{40}$ ]] \
      && git cat-file -e "${JMODGUARD_DIFF_BASE}^{commit}" 2>/dev/null \
      && git cat-file -e "${JMODGUARD_DIFF_HEAD}^{commit}" 2>/dev/null \
      && { [ "${JMODGUARD_REQUIRE_DESCENDANT:-0}" != 1 ] \
           || git merge-base --is-ancestor "$JMODGUARD_DIFF_BASE" "$JMODGUARD_DIFF_HEAD" 2>/dev/null; }; then
    local range_base="$JMODGUARD_DIFF_BASE"
    if [ "${GITHUB_EVENT_NAME:-}" = pull_request ]; then
      range_base="$(git merge-base "$range_base" "$JMODGUARD_DIFF_HEAD")"
    fi
    git diff --check "$range_base" "$JMODGUARD_DIFF_HEAD"
    return 0
  fi
  if git rev-parse --verify --quiet "${base_ref}^{commit}" >/dev/null; then
    if ! merge_base="$(git merge-base "$base_ref" HEAD)"; then
      merge_base="$base_ref"
    fi
    # Main checkouts have origin/main == HEAD, so merge-base vs the
    # working tree is empty. Compare the first-parent patch in that case.
    if [ "$(git rev-parse "$merge_base")" = "$(git rev-parse HEAD)" ]; then
      if git rev-parse --verify --quiet HEAD^ >/dev/null; then
        echo "ci-preflight: git diff --check HEAD^ HEAD (base $base_ref is HEAD)"
        git diff --check HEAD^ HEAD
        return 0
      fi
    fi
    echo "ci-preflight: git diff --check $merge_base"
    git diff --check "$merge_base"
    return 0
  fi
  echo "ci-preflight: git diff --check (working tree; base $base_ref not found)"
  git diff --check
}

ensure_npm_prefix() {
  local prefix=$1
  local lockfile="$root/$prefix/package-lock.json"
  local stamp="$root/$prefix/node_modules/.jmodguard-lock-sha"
  local lock_key="" platform_id="" lock_sha="" lock_path="" tmp_stamp=""
  if [ -f "$lockfile" ]; then
    lock_sha="$(sha256sum "$lockfile" | awk '{print $1}')"
    platform_id="$(uname -s)-$(uname -m)-$(node -v 2>/dev/null || echo unknown)"
    lock_key="${platform_id}:${lock_sha}"
  fi

  _ensure_npm_prefix_body() {
    if [ "${GITHUB_ACTIONS:-}" = true ] || [ "${JMODGUARD_FORCE_NPM_CI:-0}" = 1 ] \
      || [ ! -d "$root/$prefix/node_modules" ] \
      || [ -z "$lock_key" ] \
      || [ ! -f "$stamp" ] \
      || [ "$(cat "$stamp" 2>/dev/null || true)" != "$lock_key" ]; then
      rm -f "$stamp"
      echo "ci-preflight: npm ci --ignore-scripts --prefix $prefix"
      npm ci --ignore-scripts --prefix "$prefix"
      echo "ci-preflight: npm audit --prefix $prefix --audit-level=high"
      npm audit --prefix "$prefix" --audit-level=high
      if [ -n "$lock_key" ] && [ -d "$root/$prefix/node_modules" ]; then
        tmp_stamp="$(mktemp "$root/$prefix/node_modules/.jmodguard-lock-sha.XXXXXX")"
        printf '%s\n' "$lock_key" >"$tmp_stamp"
        mv -f "$tmp_stamp" "$stamp"
      fi
    else
      echo "ci-preflight: reusing cached $prefix/node_modules (lockfile and platform match)"
      echo "ci-preflight: npm audit --prefix $prefix --audit-level=high"
      npm audit --prefix "$prefix" --audit-level=high
    fi
  }

  if command -v flock >/dev/null 2>&1; then
    lock_path="${TMPDIR:-/tmp}/jmodguard-npm-$(printf '%s' "$root/$prefix" | sha256sum | awk '{print $1}').lock"
    (
      flock -x 9
      _ensure_npm_prefix_body
    ) 9>"$lock_path"
  else
    _ensure_npm_prefix_body
  fi
}

# Rust's default embed-ui and the publication tests consume the same built assets.
need_webui_build=0
if should_run api-clippy || should_run api-embed-clippy || should_run api-test || should_run api-build \
  || should_run integration-clippy || should_run integration \
  || should_run frontend || should_run publish-tests; then
  need_webui_build=1
elif should_run dylint; then
  if [ -z "${only_names}" ] || [ -z "${JMODGUARD_DYLINT_PACKAGES:-}" ] \
    || [[ " ${JMODGUARD_DYLINT_PACKAGES} " == *" jmodguard-api "* ]] \
    || [[ " ${JMODGUARD_DYLINT_PACKAGES} " == *" jmodguard-integration-tests "* ]]; then
    need_webui_build=1
  fi
fi
if [ "$need_webui_build" -eq 1 ]; then
  bash scripts/require-host-eslint-node.sh
  ensure_npm_prefix tools/webui
  npm run build --prefix tools/webui
fi

# Every Rust Cargo invocation passes --locked; run the explicit workspace
# lockfile check once in full preflight and once in the supply-chain lane
# (which select-checks always adds to every Rust/publication plan).
if [ -z "${only_names}" ] || should_run supply-chain; then
  echo 'ci-preflight: cargo update --workspace --locked'
  cargo update --workspace --locked
fi

if should_run fmt; then
  echo 'ci-preflight: cargo fmt --check'
  cargo fmt --check
fi

if should_run dylint; then
  echo 'ci-preflight: bash scripts/dylint-test.sh'
  bash scripts/dylint-test.sh
  echo 'ci-preflight: bash scripts/dylint.sh'
  if [ -z "${only_names}" ]; then
    # Full local gates must not inherit an affected-only CI scope.
    env JMODGUARD_DYLINT_PACKAGES= bash scripts/dylint.sh
  else
    bash scripts/dylint.sh
  fi
  # Publish the pinned dylint tools and prebuilt libraries this run produced
  # into $JMODGUARD_CI_PREFIX so the next run restores them from the CI tool
  # cache instead of reinstalling and rebuilding.
  echo 'ci-preflight: bash scripts/ci-dylint-libs.sh'
  bash scripts/ci-dylint-libs.sh
fi

if should_run contracts; then
  whitespace_check
  echo 'ci-preflight: bash scripts/select-checks-test.sh'
  bash scripts/select-checks-test.sh
fi

if should_run publish-tests; then
  echo 'ci-preflight: bash scripts/publish-image-test.sh'
  bash scripts/publish-image-test.sh
  bash scripts/prepare-publication-test.sh
  echo 'ci-preflight: bash scripts/reuse-pr-validation-test.sh'
  bash scripts/reuse-pr-validation-test.sh
fi

if should_run bootstrap; then
  echo 'ci-preflight: bash scripts/bootstrap-container-test.sh'
  bash scripts/bootstrap-container-test.sh
fi

# Cargo's build messages identify final executables even when intermediate
# test artifacts use a different directory layout.
build_smoke_service() {
  local package=$1
  echo "ci-preflight: cargo build --locked -p $package" >&2
  cargo build --locked -p "$package" --message-format=json-render-diagnostics \
    | jq -ers --arg name "$package" '
        map(select(.reason == "compiler-artifact" and .target.name == $name
          and .executable != null))
        | if length == 1 then .[0].executable
          else error("expected one executable for " + $name)
          end
      '
}

run_dual_process_smoke() {
  local bot api
  bot="$(build_smoke_service jmodguard-bot)" || return $?
  api="$(build_smoke_service jmodguard-api)" || return $?
  echo 'ci-preflight: cargo test --locked -p jmodguard-integration-tests --test dual_process_smoke -- --ignored --nocapture'
  JMODGUARD_SMOKE_BOT_BIN="$bot" JMODGUARD_SMOKE_API_BIN="$api" \
    run_timed_cargo_test cargo test --locked -p jmodguard-integration-tests --test dual_process_smoke -- --ignored --nocapture
}

if [ -z "${only_names}" ]; then
  echo 'ci-preflight: cargo clippy --locked --workspace --all-targets -- -D warnings'
  cargo clippy --locked --workspace --all-targets -- -D warnings

  echo 'ci-preflight: cargo clippy --locked -p jmodguard-api --no-default-features --all-targets -- -D warnings'
  cargo clippy --locked -p jmodguard-api --no-default-features --all-targets -- -D warnings

  echo 'ci-preflight: cargo test --locked --workspace'
  run_timed_cargo_test cargo test --locked --workspace || exit $?

  echo 'ci-preflight: cargo test --locked -p jmodguard-api --no-default-features --lib'
  run_timed_cargo_test cargo test --locked -p jmodguard-api --no-default-features --lib || exit $?
else
  # api-embed-clippy is the default-feature half of api-clippy: browser files
  # reach Rust only through embed-ui, so the API built without it cannot observe them.
  if should_run api-clippy || should_run api-embed-clippy; then
    echo 'ci-preflight: cargo clippy --locked -p jmodguard-api --all-targets -- -D warnings'
    cargo clippy --locked -p jmodguard-api --all-targets -- -D warnings
    if should_run api-clippy; then
      echo 'ci-preflight: cargo clippy --locked -p jmodguard-api --no-default-features --all-targets -- -D warnings'
      cargo clippy --locked -p jmodguard-api --no-default-features --all-targets -- -D warnings
    fi
  fi
  if should_run api-test; then
    echo 'ci-preflight: cargo test --locked -p jmodguard-api'
    run_timed_cargo_test cargo test --locked -p jmodguard-api || exit $?
  fi
  if should_run api-no-default; then
    echo 'ci-preflight: cargo test --locked -p jmodguard-api --no-default-features --lib'
    run_timed_cargo_test cargo test --locked -p jmodguard-api --no-default-features --lib || exit $?
    echo 'ci-preflight: cargo build --locked -p jmodguard-api --no-default-features'
    cargo build --locked -p jmodguard-api --no-default-features
  fi
  if should_run api-build; then
    echo 'ci-preflight: cargo build --locked -p jmodguard-api'
    cargo build --locked -p jmodguard-api
  fi
  if should_run bot-clippy; then
    echo 'ci-preflight: cargo clippy --locked -p jmodguard-bot --all-targets -- -D warnings'
    cargo clippy --locked -p jmodguard-bot --all-targets -- -D warnings
  fi
  if should_run bot-test; then
    echo 'ci-preflight: cargo test --locked -p jmodguard-bot'
    run_timed_cargo_test cargo test --locked -p jmodguard-bot || exit $?
  fi
  if should_run bot-build; then
    echo 'ci-preflight: cargo build --locked -p jmodguard-bot'
    cargo build --locked -p jmodguard-bot
  fi
  if should_run runtime-clippy; then
    echo 'ci-preflight: cargo clippy --locked -p jmodguard-runtime --all-targets -- -D warnings'
    cargo clippy --locked -p jmodguard-runtime --all-targets -- -D warnings
  fi
  if should_run runtime; then
    echo 'ci-preflight: cargo test --locked -p jmodguard-runtime'
    run_timed_cargo_test cargo test --locked -p jmodguard-runtime || exit $?
  fi
  if should_run updater-clippy; then
    echo 'ci-preflight: cargo clippy --locked -p jmodguard-updater --all-targets -- -D warnings'
    cargo clippy --locked -p jmodguard-updater --all-targets -- -D warnings
  fi
  if should_run updater; then
    echo 'ci-preflight: cargo test --locked -p jmodguard-updater'
    run_timed_cargo_test cargo test --locked -p jmodguard-updater || exit $?
  fi
  if should_run core-clippy; then
    echo 'ci-preflight: cargo clippy --locked -p jmodguard --all-targets -- -D warnings'
    cargo clippy --locked -p jmodguard --all-targets -- -D warnings
  fi
  if should_run core; then
    case "${JMODGUARD_RUST_TEST_SCOPE:-}" in
      "")
        echo 'ci-preflight: cargo test --locked -p jmodguard'
        run_timed_cargo_test cargo test --locked -p jmodguard || exit $?
        ;;
      lib)
        echo 'ci-preflight: cargo test --locked -p jmodguard --lib'
        run_timed_cargo_test cargo test --locked -p jmodguard --lib || exit $?
        ;;
      tests-and-doc)
        echo "ci-preflight: cargo test --locked -p jmodguard --test '*'"
        run_timed_cargo_test cargo test --locked -p jmodguard --test '*' || exit $?
        echo 'ci-preflight: cargo test --locked -p jmodguard --doc'
        run_timed_cargo_test_doctests --locked -p jmodguard || exit $?
        ;;
      *)
        echo "ci-preflight: invalid JMODGUARD_RUST_TEST_SCOPE=${JMODGUARD_RUST_TEST_SCOPE}" >&2
        exit 2
        ;;
    esac
  fi
  if should_run integration-clippy; then
    echo 'ci-preflight: cargo clippy --locked -p jmodguard-integration-tests --all-targets -- -D warnings'
    cargo clippy --locked -p jmodguard-integration-tests --all-targets -- -D warnings
  fi
  if should_run integration; then
    echo 'ci-preflight: cargo test --locked -p jmodguard-integration-tests'
    run_timed_cargo_test cargo test --locked -p jmodguard-integration-tests || exit $?
    run_dual_process_smoke || exit $?
  fi
fi

if should_run boundaries; then
  echo 'ci-preflight: bash scripts/check-service-boundaries-test.sh'
  bash scripts/check-service-boundaries-test.sh
  echo 'ci-preflight: bash scripts/check-service-boundaries.sh'
  bash scripts/check-service-boundaries.sh
fi

if should_run contracts; then
  echo 'ci-preflight: bash scripts/check-pinned-facts.sh'
  bash scripts/check-pinned-facts.sh

  echo 'ci-preflight: bash scripts/check-smt-models.sh'
  bash scripts/check-smt-models.sh

  echo 'ci-preflight: bash scripts/check-shellcheck.sh'
  bash scripts/check-shellcheck.sh

  echo 'ci-preflight: bash scripts/public-install-acceptance-test.sh'
  bash scripts/public-install-acceptance-test.sh

  echo 'ci-preflight: bash scripts/dependabot-config-test.sh'
  bash scripts/dependabot-config-test.sh
fi

if should_run pullfrog; then
  bash scripts/require-host-eslint-node.sh
  ensure_npm_prefix tools/eslint
  echo 'ci-preflight: eslint scripts/pullfrog-command-check.mjs scripts/pullfrog-command-check.test.mjs'
  "$root/tools/eslint/node_modules/.bin/eslint" -c "$root/tools/eslint/eslint.config.js" \
    scripts/pullfrog-command-check.mjs scripts/pullfrog-command-check.test.mjs
  run_node_test scripts/pullfrog-command-check.test.mjs || exit $?
fi

if should_run frontend; then
  frontend_mode="${JMODGUARD_FRONTEND_MODE:-}"
  case "$frontend_mode" in
    ""|lint|state) ;;
    *)
      echo "ci-preflight: invalid JMODGUARD_FRONTEND_MODE=${frontend_mode}" >&2
      exit 2
      ;;
  esac
  echo 'ci-preflight: bash scripts/require-host-eslint-node.sh'
  bash scripts/require-host-eslint-node.sh

  if [ "$frontend_mode" != state ]; then
    ensure_npm_prefix tools/eslint

    echo 'ci-preflight: bash tools/eslint-web-selftest.sh'
    bash tools/eslint-web-selftest.sh
    echo 'ci-preflight: tsc --noEmit -p tools/eslint/tsconfig.json'
    "$root/tools/eslint/node_modules/.bin/tsc" --noEmit -p "$root/tools/eslint/tsconfig.json"
    echo 'ci-preflight: tsc --noEmit -p tools/eslint/tsconfig.node.json'
    "$root/tools/eslint/node_modules/.bin/tsc" --noEmit -p "$root/tools/eslint/tsconfig.node.json"
    run_node_test tools/eslint/test-flake.test.js || exit $?
    node scripts/check-test-flakes.mjs eslint

    run_node_test scripts/frontend-api-contract-test.mjs || exit $?
    run_node_test scripts/frontend-modules-test.mjs || exit $?
  fi
  if [ "$frontend_mode" != lint ]; then
    run_node_test scripts/frontend-state-test.mjs || exit $?
  fi
  if [ "$frontend_mode" != state ]; then
    run_node_test scripts/frontend-contrast-test.mjs || exit $?
    run_node_test scripts/frontend-warmup-test.mjs || exit $?
    run_node_test scripts/frontend-sr-only-test.mjs || exit $?
    run_node_test scripts/package-webui-test.mjs || exit $?
    run_node_test scripts/administration-state-test.mjs || exit $?
  fi
fi

if [ -z "${only_names}" ]; then
  run_dual_process_smoke || exit $?

  echo 'ci-preflight: cargo build --locked -p jmodguard-api --no-default-features'
  cargo build --locked -p jmodguard-api --no-default-features
fi

if should_run runner-tests; then
  # Regression suites for the CI runner scripts themselves, on real Cargo/rustc.
  # Application changes cannot affect them; their own inputs select this group.
  echo 'ci-preflight: bash scripts/ci-timed-cargo-test.sh'
  bash scripts/ci-timed-cargo-test.sh

  echo 'ci-preflight: bash scripts/ci-preflight-test.sh'
  bash scripts/ci-preflight-test.sh
fi

if should_run supply-chain; then
  ensure_cargo_tool cargo-deny cargo-deny "$cargo_deny_version"
  ensure_cargo_tool cargo-audit cargo-audit "$cargo_audit_version"

  echo 'ci-preflight: cargo deny --workspace check bans licenses sources'
  cargo deny --workspace check bans licenses sources

  echo 'ci-preflight: cargo audit'
  run_cargo_audit_gate
fi

echo 'ci-preflight: CI test gates passed'
