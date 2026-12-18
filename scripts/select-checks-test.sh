#!/usr/bin/env bash
# Selector expectations are the path groups, not the script's internal order.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
selector="$root/scripts/select-checks.sh"
unset JMODGUARD_REQUIRE_DESCENDANT

fail() {
  echo "select-checks-test: $*" >&2
  exit 1
}

expect() {
  local name="$1"
  shift
  local actual
  actual="$(bash "$selector" plan --files "$@" | sort)"
  local expected
  expected="$(printf '%s\n' "$@" >/dev/null; printf '%s\n' "$name" | tr ' ' '\n' | sort)"
  # $name is the expected groups as a single string. Re-parse below.
  expected="$(printf '%s\n' $name | sort)"
  if [ "$actual" != "$expected" ]; then
    echo "select-checks-test: ${1:-files} expected:" >&2
    printf '%s\n' "$expected" >&2
    echo "actual:" >&2
    printf '%s\n' "$actual" >&2
    exit 1
  fi
}

expect_each() {
  local groups="$1" path
  shift
  for path in "$@"; do
    expect "$groups" "$path"
  done
}

api_groups="api-clippy api-test api-no-default"
api_embed_groups="api-embed-clippy api-test api-build"
bot_groups="bot-clippy bot-test"
runtime_groups="runtime-clippy runtime"
updater_groups="updater-clippy updater"
core_groups="core-clippy core"
integration_groups="integration-clippy integration"
rust="contracts fmt dylint $api_groups $bot_groups $runtime_groups $updater_groups $core_groups $integration_groups boundaries supply-chain remote-database publish-tests bootstrap"
all="contracts frontend fmt dylint $api_groups $bot_groups $runtime_groups $updater_groups $core_groups $integration_groups boundaries publish-tests bootstrap pullfrog runner-tests supply-chain remote-database"

expect "contracts" docs/INSTALL.md
expect "contracts" README.md
expect "contracts" config.example.toml
expect "contracts" AGENTS.md
expect "contracts" Makefile
expect "contracts runner-tests" docs/CI.md
# Browser files reach Rust only through the default embed-ui feature, so they
# skip the API built without it. A real API change still runs both halves once,
# and integration subsumes the standalone default-feature API/bot builds.
expect "contracts frontend $api_embed_groups supply-chain" frontend/app.js frontend/administration/index.html
expect "contracts frontend $api_embed_groups publish-tests supply-chain" tools/webui/bun.lock
expect "contracts frontend $api_embed_groups publish-tests supply-chain" tools/webui/build.mjs
expect "contracts frontend fmt dylint $api_groups boundaries $integration_groups supply-chain" frontend/app.js crates/api/src/lib.rs
expect_each "contracts frontend" \
  scripts/frontend-api-contract-test.mjs scripts/frontend-modules-test.mjs scripts/frontend-state-test.mjs scripts/frontend-state-harness.mjs scripts/frontend-state-tests/01-bans-and-dashboard.mjs scripts/frontend-test-assert.mjs scripts/frontend-test-loader.mjs scripts/frontend-contrast-test.mjs \
  scripts/frontend-warmup-test.mjs scripts/frontend-sr-only-test.mjs scripts/package-webui.mjs \
  scripts/package-webui-test.mjs scripts/administration-state-test.mjs scripts/require-host-eslint-node.sh \
  tools/eslint/package.json tools/eslint/tsconfig.json tools/eslint/tsconfig.node.json tools/eslint-web-selftest.sh
expect_each "contracts fmt dylint $api_groups boundaries $integration_groups supply-chain" crates/api/src/lib.rs crates/api/clippy.toml
expect "contracts fmt dylint $api_groups boundaries $integration_groups supply-chain" crates/api/Cargo.toml
expect_each "contracts frontend fmt dylint $api_groups boundaries $integration_groups supply-chain" \
  crates/api/src/web/api_contract_fixtures.json crates/api/src/web/template_preview_cases.json
expect_each "contracts fmt dylint $integration_groups boundaries supply-chain" \
  crates/integration-tests/src/lib.rs crates/integration-tests/tests/dual_process_smoke.rs
expect "contracts fmt dylint $integration_groups remote-database supply-chain" crates/integration-tests/Cargo.toml
expect_each "contracts fmt dylint remote-database boundaries supply-chain" \
  crates/integration-tests/tests/remote_database_smoke.rs crates/integration-tests/tests/guild_store_smoke.rs
expect "contracts frontend publish-tests supply-chain" Dockerfile.webui
expect_each "contracts fmt dylint $bot_groups $api_groups $updater_groups boundaries $integration_groups supply-chain remote-database" \
  crates/bot/src/main.rs crates/bot/src/action_worker.rs crates/bot/Cargo.toml crates/bot/clippy.toml
expect "contracts fmt $bot_groups bot-build updater core bootstrap publish-tests supply-chain" Dockerfile.bot
expect "contracts fmt $api_groups updater core boundaries $integration_groups bootstrap publish-tests supply-chain" Dockerfile.api
expect_each "contracts fmt dylint $runtime_groups boundaries $core_groups $integration_groups supply-chain" crates/runtime/src/lib.rs crates/runtime/Cargo.toml
expect_each "contracts fmt dylint $updater_groups $api_groups api-build $bot_groups bot-build boundaries supply-chain" crates/updater/src/lib.rs crates/updater/Cargo.toml
expect_each "contracts dylint supply-chain" \
  dylint.toml tools/dylint/test-flake/src/lib.rs scripts/dylint.sh scripts/dylint-test.sh scripts/ci-dylint-libs.sh
expect_each "contracts frontend dylint supply-chain" scripts/check-test-flakes.mjs scripts/check-test-flakes.test.mjs tools/test-flake-allowlist.tsv
expect_each "contracts bootstrap supply-chain" scripts/bootstrap-container.sh scripts/bootstrap-container-test.sh
expect "contracts remote-database supply-chain" scripts/ci-remote-database.sh
expect_each "contracts boundaries supply-chain" scripts/check-service-boundaries.sh scripts/check-service-boundaries-test.sh
expect_each "contracts pullfrog" \
  scripts/pullfrog-command-check.mjs scripts/pullfrog-command-check.test.mjs .github/workflows/pullfrog.yml .github/dependabot.yml
expect_each "contracts" scripts/public-install-acceptance-test.sh scripts/dependabot-config-test.sh scripts/check-pinned-facts.sh scripts/check-smt-models.sh tests/models/case-pagination.smt2 tests/models/expected-verdicts.tsv .githooks/pre-push scripts/install-git-hooks.sh .cargo/mutants.toml tools/agent-evals/run.mjs tools/agent-evals/run.test.mjs
expect "contracts fmt dylint $core_groups boundaries supply-chain" tests/libsql_sqlite3_parser_utf8.rs
# The runner regression suites follow their own inputs, not application code.
expect "contracts runner-tests supply-chain" scripts/ci-ensure-cargo-tool.sh
expect "contracts frontend runner-tests" scripts/ci-frontend-node-timeout.sh
expect_each "contracts runner-tests" \
  scripts/ci-cargo-log.sh \
  scripts/ci-preflight-test.sh \
  scripts/ci-preflight-node-test-files.txt \
  scripts/ci-run-timed-cargo-test.sh \
  scripts/ci-timed-cargo-test.sh
expect "$rust runner-tests" rust-toolchain.toml
# Core consumers need coverage, but independent packages and shell fixtures do not.
core="contracts fmt dylint $api_groups $bot_groups $updater_groups $core_groups $integration_groups boundaries supply-chain remote-database"
# all_rust groups shared src/migrations skip on purpose. A new rust group must
# join $core or this list; leaving it out of both is a silent shared-source skip.
core_omits="$runtime_groups publish-tests bootstrap"
expect "$core" src/config.rs src/db.rs
expect "$core" config.example.toml src/config.rs
expect "$core" migrations/guild/0016_baseline.sql
expect_each "$core frontend" src/log_embeds.rs src/types.rs
for group in $rust; do
  case " $core $core_omits " in
    *" $group "*) ;;
    *) fail "rust group $group is neither a core consumer nor an explicit omission" ;;
  esac
done
for group in $core_omits; do
  case " $rust " in
    *" $group "*) ;;
    *) fail "core omission $group is not in the rust plan" ;;
  esac
  case " $core " in
    *" $group "*) fail "core omission $group is selected for shared source" ;;
  esac
done
expect "$rust" vendor/tokio-tungstenite/src/lib.rs
expect_each "$rust" Cargo.lock deny.toml Cargo.toml clippy.toml .config/nextest.toml
expect_each "$all" .github/workflows/ci.yml .github/workflows/publish.yml \
  scripts/select-checks.sh scripts/select-checks-test.sh scripts/ci-workflow-test.mjs scripts/ci-preflight.sh scripts/ci-setup.sh
expect_each "contracts frontend publish-tests supply-chain" LICENSE LICENSE.md
expect "$all" mystery.bin
# After --files --, a path named like an option is still a path.
expect "$all" -- --odd.bin
expect "contracts" -- docs/INSTALL.md
expect "contracts frontend $api_embed_groups supply-chain" -- frontend/app.js --odd.md
expect "contracts updater publish-tests supply-chain" scripts/publish-image.sh
expect_each "contracts publish-tests supply-chain" \
  scripts/publish-image-test.sh scripts/prepare-publication.sh scripts/prepare-publication-test.sh \
  scripts/reuse-pr-validation.sh scripts/reuse-pr-validation-test.sh \
  .release-please-manifest.json release-please-config.json
expect "$rust" .release-please-manifest.json CHANGELOG.md Cargo.lock Cargo.toml

expect_scan() {
  local expected="$1"
  shift
  [[ "$(bash "$selector" socket --files "$@")" == "$expected" ]] || fail "dependency scan selection for $*"
}
for path in docs/INSTALL.md README.md frontend/app.js frontend/types.d.ts frontend/api-types.d.ts tools/eslint/tsconfig.json tools/eslint/tsconfig.node.json crates/api/src/lib.rs crates/api/clippy.toml crates/api/src/web/api_contract_fixtures.json crates/bot/src/main.rs crates/bot/clippy.toml src/db.rs tools/webui/build.mjs tools/webui/mantine.d.ts .release-please-manifest.json release-please-config.json; do
  expect_scan false "$path"
done
for path in Cargo.lock crates/api/Cargo.toml tools/webui/bun.lock tools/eslint/package.json docs/example/package.json .github/workflows/socket.yml .gitignore docs/example/.gitignore mystery.bin; do
  expect_scan true "$path"
done
expect_scan true docs/INSTALL.md tools/webui/bun.lock

scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT

# A typo in a route must fail before emitting a partial plan.
sed 's/^      add bootstrap$/      add bootstap/' "$selector" >"$scratch/invalid-selector.sh"
unknown_status=0
bash "$scratch/invalid-selector.sh" plan --files scripts/bootstrap-container.sh >"$scratch/unknown-plan" 2>"$scratch/unknown-error" || unknown_status=$?
[[ "$unknown_status" == 2 ]] || fail "unknown check group exited $unknown_status; expected 2"
[[ ! -s "$scratch/unknown-plan" ]] || fail 'unknown check group emitted a plan'
grep -Fxq 'select-checks: unknown check group: bootstap' "$scratch/unknown-error" || fail 'unknown check group diagnostic omitted the misspelling'

# Exercise actual Git ranges, deletions/renames, and job selection.
git init -q --initial-branch=main "$scratch/repo"
(
  cd "$scratch/repo"
  git config user.name 'Selector test'
  git config user.email 'selector@example.invalid'
  mkdir -p src frontend docs
  echo base >src/config.rs
  git add .
  git commit -qm base
  base="$(git rev-parse HEAD)"
  git switch -qc test-pr
  echo frontend >frontend/app.js
  git add .
  git commit -qm frontend
  echo change >>src/config.rs
  git commit -qam core
  head="$(git rev-parse HEAD)"
  # A later docs-only commit must not hide earlier code changes in the PR/push.
  echo notes >docs/new.md
  git add .
  git commit -qm docs
  docs_head="$(git rev-parse HEAD)"
  export JMODGUARD_DIFF_BASE="$base" JMODGUARD_DIFF_HEAD="$docs_head"
  for event in pull_request push; do
    GITHUB_EVENT_NAME="$event" GITHUB_REF_TYPE=branch bash "$selector" plan >"$scratch/$event"
  done
  # A deletion and rename must select both affected surfaces.
  git rm -q frontend/app.js
  git mv src/config.rs docs/moved.md
  git commit -qm rename
  JMODGUARD_DIFF_BASE="$head" JMODGUARD_DIFF_HEAD="$(git rev-parse HEAD)" \
    GITHUB_EVENT_NAME=pull_request bash "$selector" plan >"$scratch/rename"
  # Proven empty PR changes are cheap; unavailable history is a full plan.
  JMODGUARD_DIFF_BASE="$base" JMODGUARD_DIFF_HEAD="$base" GITHUB_EVENT_NAME=pull_request \
    bash "$selector" plan >"$scratch/empty"
  JMODGUARD_DIFF_BASE=0000000000000000000000000000000000000000 GITHUB_EVENT_NAME=push \
    bash "$selector" plan >"$scratch/missing"
  JMODGUARD_DIFF_BASE=0000000000000000000000000000000000000000 GITHUB_EVENT_NAME=push \
    bash "$selector" socket >"$scratch/scan-missing"
  # A later docs commit must not hide a dependency change in the same PR.
  mkdir -p tools/webui
  echo '{}' >tools/webui/package.json
  git add .
  git commit -qm manifest
  echo more >>docs/new.md
  git commit -qam docs-after-manifest
  JMODGUARD_DIFF_BASE="$base" JMODGUARD_DIFF_HEAD="$(git rev-parse HEAD)" GITHUB_EVENT_NAME=pull_request \
    bash "$selector" socket >"$scratch/scan-history"
  # Deleting or renaming a manifest still needs a scan.
  manifest_head="$(git rev-parse HEAD)"
  git mv tools/webui/package.json docs/former-manifest.txt
  git commit -qm move-manifest
  JMODGUARD_DIFF_BASE="$manifest_head" JMODGUARD_DIFF_HEAD="$(git rev-parse HEAD)" GITHUB_EVENT_NAME=push \
    bash "$selector" socket >"$scratch/scan-rename"

  # Release-source descendant validation narrows only when head is a descendant
  # of the already-validated commit and fails closed otherwise.
  validated="$(git rev-parse HEAD)"
  echo "release notes" >CHANGELOG.md
  echo '{".":"0.2.5"}' >.release-please-manifest.json
  git add CHANGELOG.md .release-please-manifest.json
  git commit -qm release-meta
  release_meta="$(git rev-parse HEAD)"
  JMODGUARD_DIFF_BASE="$validated" JMODGUARD_DIFF_HEAD="$release_meta" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=branch \
    bash "$selector" plan >"$scratch/descendant-meta"

  echo '[package]' >Cargo.toml
  echo '# lock' >Cargo.lock
  git add Cargo.toml Cargo.lock
  git commit -qm release-cargo
  release_cargo="$(git rev-parse HEAD)"
  JMODGUARD_DIFF_BASE="$validated" JMODGUARD_DIFF_HEAD="$release_cargo" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=branch \
    bash "$selector" plan >"$scratch/descendant-cargo"

  echo unknown >mystery.bin
  git add mystery.bin
  git commit -qm release-unclassified
  release_unclassified="$(git rev-parse HEAD)"
  JMODGUARD_DIFF_BASE="$validated" JMODGUARD_DIFF_HEAD="$release_unclassified" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=branch \
    bash "$selector" plan >"$scratch/descendant-unclassified"

  # Non-descendant: earlier ancestor, sibling branch, and orphan branch.
  JMODGUARD_DIFF_BASE="$validated" JMODGUARD_DIFF_HEAD="$base" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=branch \
    bash "$selector" plan >"$scratch/non-descendant-ancestor"

  git switch -qc sibling "$base"
  mkdir -p docs
  echo sibling >docs/sibling.md
  git add docs/sibling.md
  git commit -qm sibling
  sibling="$(git rev-parse HEAD)"
  JMODGUARD_DIFF_BASE="$validated" JMODGUARD_DIFF_HEAD="$sibling" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=branch \
    bash "$selector" plan >"$scratch/non-descendant-sibling"

  git switch -q --orphan orphan-branch
  echo orphan >README.md
  git add README.md
  git commit -qm orphan
  orphan="$(git rev-parse HEAD)"
  JMODGUARD_DIFF_BASE="$validated" JMODGUARD_DIFF_HEAD="$orphan" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=branch \
    bash "$selector" plan >"$scratch/non-descendant-orphan"

  # Missing, invalid, or empty validated_sha must fail closed.
  JMODGUARD_DIFF_BASE="" JMODGUARD_DIFF_HEAD="$release_meta" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=branch \
    bash "$selector" plan >"$scratch/descendant-empty-base"
  JMODGUARD_DIFF_BASE="${validated:0:12}" JMODGUARD_DIFF_HEAD="$release_meta" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=branch \
    bash "$selector" plan >"$scratch/descendant-short-base"
  JMODGUARD_DIFF_BASE="ffffffffffffffffffffffffffffffffffffffff" JMODGUARD_DIFF_HEAD="$release_meta" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=branch \
    bash "$selector" plan >"$scratch/descendant-missing-base"

  # Schedule, workflow_dispatch, and tag pushes must never narrow even for a descendant.
  JMODGUARD_DIFF_BASE="$validated" JMODGUARD_DIFF_HEAD="$release_meta" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=schedule GITHUB_REF_TYPE=branch \
    bash "$selector" plan >"$scratch/descendant-schedule"
  JMODGUARD_DIFF_BASE="$validated" JMODGUARD_DIFF_HEAD="$release_meta" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=workflow_dispatch GITHUB_REF_TYPE=branch \
    bash "$selector" plan >"$scratch/descendant-dispatch"
  JMODGUARD_DIFF_BASE="$validated" JMODGUARD_DIFF_HEAD="$release_meta" \
    JMODGUARD_REQUIRE_DESCENDANT=1 GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=tag \
    bash "$selector" plan >"$scratch/descendant-tag"
)
for scan in missing history rename; do
  [[ "$(cat "$scratch/scan-$scan")" == true ]] || fail "scan $scan omitted dependency changes"
done
expected="$(printf '%s\n' $core frontend | sort)"
for event in pull_request push rename; do
  [[ "$(sort "$scratch/$event")" == "$expected" ]] || fail "$event omitted touched consumers"
done
[[ "$(cat "$scratch/empty")" == contracts ]] || fail 'proven empty diff should run contracts only'
[[ "$(sort "$scratch/missing")" == "$(printf '%s\n' $all | sort)" ]] || fail 'missing history must run all'
[[ "$(sort "$scratch/descendant-meta")" == "$(printf '%s\n' contracts publish-tests supply-chain | sort)" ]] \
  || fail 'descendant release metadata diff should narrow to contracts, publish-tests, and supply-chain'
[[ "$(sort "$scratch/descendant-cargo")" == "$(printf '%s\n' $rust | sort)" ]] \
  || fail 'descendant real release diff with Cargo.toml/Cargo.lock should select all Rust checks and skip frontend/pullfrog/runner-tests'
for full_case in descendant-unclassified non-descendant-ancestor non-descendant-sibling non-descendant-orphan \
  descendant-empty-base descendant-short-base descendant-missing-base \
  descendant-schedule descendant-dispatch descendant-tag; do
  [[ "$(sort "$scratch/$full_case")" == "$(printf '%s\n' $all | sort)" ]] \
    || fail "$full_case must fail closed to all groups"
done
for event in schedule workflow_dispatch; do
  [[ "$(GITHUB_EVENT_NAME="$event" bash "$selector" plan | sort)" == "$(printf '%s\n' $all | sort)" ]] || fail "$event must run all"
done
[[ "$(GITHUB_EVENT_NAME=push GITHUB_REF_TYPE=tag bash "$selector" plan | sort)" == "$(printf '%s\n' $all | sort)" ]] || fail 'tags must run all'

expect_lint_packages() {
  local expected="$1" actual
  shift
  actual="$(bash "$selector" matrix --files "$@" | node -e '''let s="";process.stdin.on("data",x=>s+=x).on("end",()=>console.log(JSON.parse(s).include.find(j=>j.lane==="dylint")?.dylint_packages ?? ""))''')"
  [[ "$actual" == "$expected" ]] || fail "lint scope for $*: expected [$expected], got [$actual]"
}
expect_lint_packages 'jmodguard-api jmodguard-integration-tests' crates/api/src/lib.rs
expect_lint_packages 'jmodguard-api jmodguard-bot jmodguard-updater jmodguard jmodguard-integration-tests' crates/bot/src/main.rs
expect_lint_packages 'jmodguard-api jmodguard-bot jmodguard-runtime jmodguard-updater jmodguard jmodguard-integration-tests' crates/runtime/src/lib.rs
expect_lint_packages 'jmodguard-api jmodguard-bot jmodguard-updater jmodguard jmodguard-integration-tests' src/config.rs
expect_lint_packages 'jmodguard jmodguard-integration-tests' crates/integration-tests/tests/remote_database_smoke.rs
expect_lint_packages '' Cargo.lock
expect_lint_packages '' dylint.toml crates/api/src/lib.rs
expect_lint_packages '' mystery.bin
bash "$selector" matrix --files docs/INSTALL.md >"$scratch/docs.json"
bash "$selector" matrix --files src/db.rs >"$scratch/core.json"
bash "$selector" matrix --files frontend/app.js >"$scratch/frontend.json"
bash "$selector" matrix --files crates/updater/src/lib.rs >"$scratch/updater.json"
bash "$selector" matrix --files Dockerfile.bot >"$scratch/docker-bot.json"
node --input-type=module - "$scratch" <<'JS'
import fs from "node:fs";
import assert from "node:assert/strict";
const read = name => JSON.parse(fs.readFileSync(`${process.argv[2]}/${name}.json`));
const rustLanes = jobs => jobs.filter(j => j.lane.startsWith("rust-")).map(j => [j.lane, j.groups]);
const docs = read("docs").include;
assert.equal(docs.length, 1);
assert.equal(docs[0].groups, "contracts");
assert.equal(docs[0].rust, false);
assert.equal(docs[0].need_bun, false);
const core = read("core").include;
assert.equal(core.find(j => j.lane === "remote-database-integration").need_bun, true);
assert.equal(core.find(j => j.lane === "remote-database-bunny").need_bun, false);
assert.deepEqual(rustLanes(core), [
  ["rust-clippy-services", "api-clippy bot-clippy integration-clippy"],
  ["rust-clippy-core", "core-clippy updater-clippy boundaries"],
  ["rust-api", "api-test"],
  ["rust-api-no-default", "api-no-default"],
  ["rust-bot-1", "bot-test"],
  ["rust-bot-2", "bot-test"],
  ["rust-integration", "integration"],
  ["rust-updater", "updater"],
  ["rust-core-1", "core"],
  ["rust-core-2", "core"],
  ["rust-core-tests", "core"],
]);
assert.deepEqual(
  core.filter(j => j.lane.startsWith("remote-database")).map(j => [j.lane, j.remote_targets, j.need_node]),
  [
    ["remote-database-integration", "remote_database_smoke guild_store_smoke", true],
    ["remote-database-bunny", "bunny_evidence", false],
  ],
);
assert.deepEqual(
  core.filter(j => j.lane.startsWith("rust-core")).map(j => [j.lane, j.rust_test_scope, j.nextest_partition, j.skip_doctests]),
  [
    ["rust-core-1", "lib", "hash:1/2", "1"],
    ["rust-core-2", "lib", "hash:2/2", "1"],
    ["rust-core-tests", "tests-and-doc", "", "0"],
  ],
);
assert.deepEqual(
  core.filter(j => j.lane.startsWith("rust-bot")).map(j => [j.lane, j.nextest_partition, j.skip_doctests]),
  [
    ["rust-bot-1", "hash:1/2", "0"],
    ["rust-bot-2", "hash:2/2", "1"],
  ],
);
const frontend = read("frontend").include;
assert.deepEqual(
  frontend.filter(j => j.lane.startsWith("frontend-")).map(j => [j.lane, j.frontend_mode, j.frontend_state_shards, j.fetch_depth, j.need_bun]),
  [
    ["frontend-lint", "lint", "", 0, true],
    ["frontend-state-1", "state", "1/4,2/4", 1, true],
    ["frontend-state-2", "state", "3/4,4/4", 1, true],
  ],
);
assert.deepEqual(rustLanes(frontend), [
  ["rust-clippy-services", "api-embed-clippy"],
  ["rust-api", "api-test"],
  ["rust-integration", "api-build"],
]);
assert.deepEqual(rustLanes(read("updater").include), [
  ["rust-clippy-services", "api-clippy bot-clippy"],
  ["rust-clippy-core", "updater-clippy boundaries"],
  ["rust-api", "api-test"],
  ["rust-api-no-default", "api-no-default"],
  ["rust-bot-1", "bot-test"],
  ["rust-bot-2", "bot-test"],
  ["rust-integration", "api-build bot-build"],
  ["rust-updater", "updater"],
]);
assert.deepEqual(rustLanes(read("docker-bot").include), [
  ["rust-clippy-services", "bot-clippy"],
  ["rust-bot-1", "bot-test"],
  ["rust-bot-2", "bot-test"],
  ["rust-integration", "bot-build"],
  ["rust-updater", "updater"],
  ["rust-core-1", "core"],
  ["rust-core-2", "core"],
  ["rust-core-tests", "core"],
]);
JS
# Matrix scheduling must neither omit any selected gate nor exceed GitHub's
# 20-job public concurrency cap, while sharded lanes cover disjoint slices.
for path in docs/INSTALL.md frontend/app.js Dockerfile.bot crates/api/src/lib.rs crates/bot/src/main.rs crates/bot/src/action_worker.rs \
  crates/runtime/src/lib.rs crates/updater/src/main.rs crates/integration-tests/src/lib.rs src/db.rs src/types.rs scripts/check-service-boundaries.sh Cargo.lock mystery.bin; do
  bash "$selector" plan --files "$path" >"$scratch/plan"
  bash "$selector" matrix --files "$path" >"$scratch/matrix.json"
  node --input-type=module - "$scratch" <<'JS'
import fs from "node:fs";
import assert from "node:assert/strict";
const root = process.argv[2];
const expected = fs.readFileSync(`${root}/plan`, "utf8").trim().split(/\s+/).sort();
const jobs = JSON.parse(fs.readFileSync(`${root}/matrix.json`, "utf8")).include;
assert.ok(jobs.length <= 20, `matrix exceeds 20 concurrent jobs: ${jobs.length}`);
const uniqueGroups = [...new Set(jobs.flatMap(job => job.groups.split(" ")))].sort();
assert.deepEqual(uniqueGroups, expected);
const shardedGroups = new Set(["frontend", "bot-test", "core", "remote-database"]);
const counts = new Map();
for (const job of jobs) {
  for (const g of job.groups.split(" ")) counts.set(g, (counts.get(g) ?? 0) + 1);
}
for (const [g, count] of counts) {
  if (!shardedGroups.has(g)) assert.equal(count, 1, `non-sharded group ${g} duplicated across lanes`);
}
for (const job of jobs.filter(job => job.lane.startsWith("rust-"))) {
  const needsRust = job.groups.split(" ").some(g => g !== "boundaries");
  assert.equal(job.rust, needsRust);
  assert.equal(job.timeout, 90);
  assert.equal(job.fetch_depth, 1);
}
// Every shared-key cache bucket must have at most one saver, and exactly one
// whenever at least one save-eligible Rust lane in that bucket is selected.
const bucketOf = lane =>
  lane.startsWith("rust-") ? "rust" :
  lane.startsWith("remote-database") ? "remote-database" :
  lane;
const saversByBucket = new Map();
const rustBuckets = new Set();
for (const job of jobs) {
  const bucket = bucketOf(job.lane);
  if (job.rust && job.lane !== "quick") rustBuckets.add(bucket);
  if (job.save_rust_cache) {
    assert.equal(job.rust, true, `non-rust lane ${job.lane} must not save rust cache`);
    saversByBucket.set(bucket, [...(saversByBucket.get(bucket) ?? []), job.lane]);
  }
}
for (const bucket of rustBuckets) {
  assert.equal((saversByBucket.get(bucket) ?? []).length, 1,
    `bucket ${bucket} must have exactly one cache saver, got: ${JSON.stringify(saversByBucket.get(bucket) ?? [])}`);
}
if (jobs.some(j => j.lane === "rust-integration")) {
  assert.deepEqual(saversByBucket.get("rust"), ["rust-integration"]);
}
if (jobs.some(j => j.lane === "remote-database-integration")) {
  assert.deepEqual(saversByBucket.get("remote-database"), ["remote-database-integration"]);
}
JS
done
echo 'select-checks-test: ok'
