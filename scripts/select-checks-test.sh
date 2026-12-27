#!/usr/bin/env bash
# Risky paths must select their checks, and anything unproven must select all.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
selector="$root/scripts/select-checks.sh"
unset JMODGUARD_REQUIRE_DESCENDANT

fail() {
  echo "select-checks-test: $*" >&2
  exit 1
}

same_groups() {
  local name="$1" expected="$2" actual="$3"
  expected="$(tr ' ' '\n' <<<"$expected" | sort)"
  actual="$(sort <<<"$actual")"
  [[ "$actual" == "$expected" ]] || fail "$name: missing or extra groups:"$'\n'"$(diff <(echo "$expected") <(echo "$actual"))"
}

api="api-clippy api-test api-no-default"
bot="bot-clippy bot-test"
runtime="runtime-clippy runtime"
updater="updater-clippy updater"
core="core-clippy core"
integration="integration-clippy integration"
rust="contracts fmt dylint $api $bot $runtime $updater $core $integration boundaries supply-chain remote-database publish-tests bootstrap"
all="$rust frontend pullfrog runner-tests"
# Shared source and migrations reach every crate except the runtime.
shared="contracts fmt dylint $api $bot $updater $core $integration boundaries supply-chain remote-database"

while IFS='|' read -r path expected; do
  same_groups "$path" "$expected" "$(bash "$selector" plan --files -- "$path" 2>/dev/null)"
done <<EOT
docs/INSTALL.md|contracts
frontend/app.js|contracts frontend api-embed-clippy api-test api-build supply-chain
scripts/frontend-modules-test.mjs|contracts frontend
src/db.rs|$shared
migrations/guild/0016_baseline.sql|$shared
src/types.rs|$shared frontend
crates/api/src/lib.rs|contracts fmt dylint $api $integration boundaries supply-chain
crates/api/src/web/template_preview_cases.json|contracts frontend fmt dylint $api $integration boundaries supply-chain
crates/bot/src/main.rs|contracts fmt dylint $bot $api $updater $integration boundaries supply-chain remote-database
crates/runtime/src/lib.rs|contracts fmt dylint $runtime $core $integration boundaries supply-chain
crates/updater/src/lib.rs|contracts fmt dylint $updater $api api-build $bot bot-build boundaries supply-chain
crates/integration-tests/tests/remote_database_smoke.rs|contracts fmt dylint remote-database boundaries supply-chain
Cargo.lock|$rust
rust-toolchain.toml|$rust runner-tests
tools/webui/bun.lock|contracts frontend api-embed-clippy api-test api-build publish-tests supply-chain
Dockerfile.bot|contracts fmt $bot bot-build updater core bootstrap publish-tests supply-chain
Dockerfile.api|contracts fmt $api updater core boundaries $integration bootstrap publish-tests supply-chain
scripts/publish-image.sh|contracts updater publish-tests supply-chain
scripts/reuse-pr-validation.sh|contracts publish-tests supply-chain
scripts/ci-run-timed-cargo-test.sh|contracts runner-tests
.github/workflows/pullfrog.yml|contracts pullfrog
.github/workflows/ci.yml|$all
.github/workflows/publish.yml|$all
scripts/ci-preflight.sh|$all
scripts/select-checks.sh|$all
mystery.bin|$all
--odd.bin|$all
EOT

for scan in 'docs/INSTALL.md false' 'tools/webui/bun.lock true' 'docs/example/package.json true' 'mystery.bin true'; do
  [[ "$(bash "$selector" socket --files "${scan% *}" 2>/dev/null)" == "${scan#* }" ]] || fail "dependency scan for $scan"
done

# Every selected group needs a job, and split suites need every slice.
for path in docs/INSTALL.md frontend/app.js src/db.rs crates/updater/src/lib.rs mystery.bin; do
  bash "$selector" matrix --files "$path" 2>/dev/null \
    | PLAN="$(bash "$selector" plan --files "$path" 2>/dev/null)" node --input-type=module -e '
import assert from "node:assert/strict";
import fs from "node:fs";
const jobs = JSON.parse(fs.readFileSync(0, "utf8")).include;
const groups = new Set(jobs.flatMap(job => job.groups.split(" ")));
assert.deepEqual([...groups].sort(), process.env.PLAN.split("\n").sort());
const lanes = group => jobs.filter(job => job.groups.split(" ").includes(group));
const complete = (group, slices) => {
  const [numbers, totals] = [0, 1].map(part => slices.map(slice => Number(slice.replace("hash:", "").split("/")[part])));
  assert.deepEqual(numbers.sort(), Array.from({ length: totals[0] }, (_, index) => index + 1), `${group} slices: ${slices}`);
  assert.equal(new Set(totals).size, 1, `${group} slices: ${slices}`);
};
if (groups.has("bot-test")) {
  complete("bot-test", lanes("bot-test").map(job => job.nextest_partition));
  assert.ok(lanes("bot-test").some(job => job.skip_doctests === "0"), "no lane runs the bot doctests");
}
if (groups.has("core")) {
  complete("core", lanes("core").filter(job => job.rust_test_scope === "lib").map(job => job.nextest_partition));
  assert.ok(lanes("core").some(job => job.rust_test_scope === "tests-and-doc"), "no lane runs the core test files");
}
if (groups.has("frontend")) {
  complete("frontend", lanes("frontend").filter(job => job.frontend_mode === "state").flatMap(job => job.frontend_state_shards.split(",")));
  assert.ok(lanes("frontend").some(job => job.frontend_mode === "lint"), "no lane runs the frontend lint");
}
if (groups.has("remote-database")) {
  assert.deepEqual(lanes("remote-database").flatMap(job => job.remote_targets.split(" ")).sort(),
    ["bunny_evidence", "guild_store_smoke", "remote_database_smoke"]);
}' || fail "matrix for $path does not cover its plan"
done

# Real Git ranges: base -> code change -> docs, then a rename and a sibling.
repo="$(mktemp -d)"
trap 'rm -rf "$repo"' EXIT
cd "$repo"
git init -q --initial-branch=main
git config user.name 'Selector test'
git config user.email 'selector@example.invalid'
git config commit.gpgsign false
commit() {
  git add -A
  git commit -qm "$1"
  git rev-parse HEAD
}
mkdir -p src frontend docs
echo base >src/config.rs
base="$(commit base)"
echo change >src/config.rs
echo page >frontend/app.js
commit code >/dev/null
echo notes >docs/new.md
head="$(commit docs)"
git rm -q frontend/app.js
git mv src/config.rs docs/moved.md
renamed="$(commit rename)"
git switch -qc sibling "$base"
echo sibling >README.md
sibling="$(commit sibling)"

plan_range() {
  local name="$1" expected="$2"
  shift 2
  same_groups "$name" "$expected" "$(env GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=branch "$@" bash "$selector" plan 2>/dev/null)"
}
for event in pull_request push; do
  plan_range "$event with a later docs commit" "$shared frontend" \
    GITHUB_EVENT_NAME="$event" JMODGUARD_DIFF_BASE="$base" JMODGUARD_DIFF_HEAD="$head"
done
plan_range 'deleted and renamed files' "$shared frontend" JMODGUARD_DIFF_BASE="$head" JMODGUARD_DIFF_HEAD="$renamed"
plan_range 'missing history' "$all" JMODGUARD_DIFF_BASE="$(printf '0%.0s' {1..40})" JMODGUARD_DIFF_HEAD="$head"
range=(JMODGUARD_DIFF_BASE="$head" JMODGUARD_REQUIRE_DESCENDANT=1)
plan_range 'validated ancestor' "$shared frontend" "${range[@]}" JMODGUARD_DIFF_HEAD="$renamed"
plan_range 'release source on another branch' "$all" "${range[@]}" JMODGUARD_DIFF_HEAD="$sibling"
plan_range 'nightly' "$all" GITHUB_EVENT_NAME=schedule JMODGUARD_DIFF_BASE="$base" JMODGUARD_DIFF_HEAD="$sibling"
plan_range 'tag push' "$all" GITHUB_REF_TYPE=tag JMODGUARD_DIFF_BASE="$base" JMODGUARD_DIFF_HEAD="$sibling"
echo 'select-checks-test: ok'
