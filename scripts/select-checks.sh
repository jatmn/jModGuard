#!/usr/bin/env bash
# Select affected checks for GitHub Actions or local inspection.
# Unclassified paths and diffs that cannot be proven run every check.
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
cd "$root"

usage() {
  cat <<'EOF'
Usage: bash scripts/select-checks.sh plan [--files [--] PATH...]
       bash scripts/select-checks.sh matrix [--files [--] PATH...]
       bash scripts/select-checks.sh socket [--files [--] PATH...]

plan prints selected check groups. matrix emits GitHub Actions job entries.
socket prints whether dependency inputs require a Socket scan.
After --files --, every remaining argument is a path, whatever it looks like.
PRs compare the event base/head with merge-base semantics. Pushes compare
all commits in the event before/after range. Missing history selects all checks.
When JMODGUARD_REQUIRE_DESCENDANT=1, head must be a descendant of base or all
checks are selected.
Selection reasons go to stderr; stdout is machine-readable.
EOF
}

mode=""
files=()
while [ "$#" -gt 0 ]; do
  case "$1" in
    plan|matrix|socket) mode="$1"; shift ;;
    --files)
      shift
      [ "$#" -ge 1 ] || { usage >&2; exit 2; }
      if [ "$1" = -- ]; then
        # Machine-supplied paths: a file may be named like an option.
        shift
        files+=("$@")
        set --
      fi
      while [ "$#" -gt 0 ] && [ "${1#--}" = "$1" ]; do
        files+=("$1")
        shift
      done
      ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
  esac
done
[ -n "$mode" ] || { usage >&2; exit 2; }

groups=(
  contracts frontend fmt dylint
  api-clippy api-embed-clippy api-test api-no-default api-build
  bot-clippy bot-test bot-build
  runtime-clippy runtime updater-clippy updater core-clippy core
  integration-clippy integration
  boundaries publish-tests bootstrap pullfrog runner-tests
  supply-chain remote-database
)
selected=""
full=0
dylint_full=0
dependency_scan=0

add() {
  local group
  for group in "${groups[@]}"; do
    if [ "$group" = "$1" ]; then
      case " ${selected} " in
        *" $1 "*) ;;
        *) selected="${selected} $1" ;;
      esac
      return
    fi
  done
  printf 'select-checks: unknown check group: %s\n' "$1" >&2
  exit 2
}

drop() {
  local padded=" ${selected} "
  padded="${padded// $1 / }"
  padded="${padded# }"
  selected="${padded% }"
}

add_api() {
  add api-clippy
  add api-test
  add api-no-default
  add api-build
}

add_api_embed() {
  add api-embed-clippy
  add api-test
  add api-build
}

add_bot() {
  add bot-clippy
  add bot-test
  add bot-build
}

add_runtime() {
  add runtime-clippy
  add runtime
}

add_updater() {
  add updater-clippy
  add updater
}

add_core() {
  add core-clippy
  add core
}

add_integration() {
  add integration-clippy
  add integration
}

all_groups() {
  echo "select-checks: all groups: $*" >&2
  full=1
  dylint_full=1
  selected=""
  local group
  for group in "${groups[@]}"; do
    add "$group"
  done
}

all_rust() {
  dylint_full=1
  add_api
  add_bot
  add_runtime
  add_updater
  add_core
  add_integration
  local group
  for group in fmt dylint boundaries supply-chain remote-database publish-tests bootstrap; do
    add "$group"
  done
}

# Root data is consumed by bot, API, updater and integration tests. Runtime
# deliberately does not import it.
# publish-tests and bootstrap stay out too. Every all_rust group this function
# does not add must stay listed in select-checks-test.sh core_omits.
core_consumers() {
  add_api
  add_bot
  add_updater
  add_core
  add_integration
  local group
  for group in fmt dylint boundaries remote-database; do
    add "$group"
  done
}

# jmodguard-runtime is a direct dependency of jmodguard (core);
# bot/API consume it through the root crate. Exercise those groups on runtime edits.
runtime_consumers() {
  add_core
  add_integration
}

# jmodguard-updater is a library dependency of jmodguard-api and a release
# binary in both the bot and API images (jmodguard-launcher).
updater_consumers() {
  add_api
  add_bot
  add boundaries
}

# API, updater and remote database tests exercise the bot.
bot_consumers() {
  add_api
  add_updater
  add remote-database
}

classify() {
  local path="$1"
  local top="${path%%/*}"
  # Inspect dependency inputs before surface classification: a manifest under
  # docs or a service directory still changes the repository-wide scan.
  case "/$path" in
    */Cargo.toml|*/Cargo.lock|*/package.json|*/package-lock.json|*/npm-shrinkwrap.json|*/yarn.lock|*/pnpm-lock.yaml|*/bun.lock|*/bun.lockb|*/.npmrc|*/.gitignore|/.github/workflows/socket.yml)
      dependency_scan=1 ;;
  esac
  # Frontend tests replay template previews, API wire contracts, and command/audit types.
  case "$path" in
    crates/api/src/web/api_contract_fixtures.json|crates/api/src/web/template_preview_cases.json|src/log_embeds.rs|src/types.rs)
      add frontend ;;
  esac
  case "$path" in
    .github/workflows/ci.yml|.github/workflows/publish.yml|scripts/select-checks.sh|scripts/select-checks-test.sh|scripts/ci-workflow-test.mjs|scripts/ci-preflight.sh|scripts/ci-setup.sh)
      all_groups "CI control changed: $path"
      return
      ;;
    scripts/publish-image.sh)
      # Launcher tests source the publisher to check Docker build arguments.
      add publish-tests
      add updater
      return
      ;;
    scripts/publish-image-test.sh|scripts/prepare-publication.sh|scripts/prepare-publication-test.sh|scripts/reuse-pr-validation.sh|scripts/reuse-pr-validation-test.sh|.release-please-manifest.json|release-please-config.json)
      add publish-tests
      return
      ;;
    LICENSE|LICENSE.md)
      add frontend; add publish-tests
      return
      ;;
    rust-toolchain.toml)
      # The runner regression suites drive this real Cargo and rustc.
      all_rust
      add runner-tests
      return
      ;;
    Cargo.lock|deny.toml|Cargo.toml|clippy.toml|.config/nextest.toml)
      all_rust
      return
      ;;
    dylint.toml|tools/dylint/*|scripts/dylint.sh|scripts/dylint-test.sh|scripts/ci-dylint-libs.sh)
      dylint_full=1
      add dylint
      return
      ;;
    scripts/check-test-flakes*.mjs|tools/test-flake-allowlist.tsv)
      add frontend
      add dylint
      dylint_full=1
      return
      ;;
    scripts/ci-ensure-cargo-tool.sh)
      # Installs the pinned cargo-deny and cargo-audit the supply-chain gate runs.
      add runner-tests
      add supply-chain
      return
      ;;
    scripts/ci-frontend-node-timeout.sh|scripts/ci-slow-tests.mjs)
      # Shared minimum for frontend --test-timeout gating and its runner self-test.
      add frontend
      add runner-tests
      return
      ;;
    scripts/ci-cargo-log.sh|scripts/ci-preflight-test.sh|scripts/ci-preflight-node-test-files.txt|scripts/ci-run-timed-cargo-test.sh|scripts/ci-timed-cargo-test.sh)
      add runner-tests
      return
      ;;
    docs/CI.md)
      # The audit-expiry self-check reads this file for the enforced date.
      add runner-tests
      return
      ;;
    crates/api/Cargo.toml)
      add fmt; add dylint; add_api; add boundaries; add_integration; add supply-chain
      return
      ;;
    crates/bot/Cargo.toml)
      add fmt; add dylint; add_bot; add boundaries; add_integration; add supply-chain
      bot_consumers
      return
      ;;
    crates/runtime/Cargo.toml)
      add fmt; add dylint; add_runtime; add boundaries; add supply-chain
      runtime_consumers
      return
      ;;
    crates/updater/Cargo.toml)
      add fmt; add dylint; add_updater; add supply-chain
      updater_consumers
      return
      ;;
    crates/integration-tests/Cargo.toml)
      add fmt; add dylint; add_integration; add remote-database; add supply-chain
      return
      ;;
    tools/webui/*)
      add frontend; add_api_embed; add publish-tests
      return
      ;;
    Dockerfile.webui)
      add frontend
      add publish-tests
      return
      ;;
    Dockerfile.bot)
      add fmt; add_bot; add updater; add core; add bootstrap; add publish-tests
      return
      ;;
    Dockerfile.api)
      add_api; add fmt; add updater; add core; add boundaries; add_integration; add bootstrap; add publish-tests
      return
      ;;
    scripts/bootstrap-container.sh|scripts/bootstrap-container-test.sh)
      add bootstrap
      return
      ;;
    scripts/ci-remote-database.sh)
      add remote-database
      return
      ;;
    scripts/check-service-boundaries.sh|scripts/check-service-boundaries-test.sh)
      add boundaries
      return
      ;;
    scripts/public-install-acceptance-test.sh|scripts/dependabot-config-test.sh|scripts/check-pinned-facts.sh|scripts/check-smt-models.sh|scripts/check-shellcheck.sh|tests/models/*.smt2|tests/models/expected-verdicts.tsv|.githooks/*|scripts/install-git-hooks.sh|.cargo/mutants.toml|tools/agent-evals/*)
      add contracts
      return
      ;;
    tests/*.rs)
      add fmt
      add dylint
      add_core
      add boundaries
      return
      ;;
    scripts/pullfrog-command-check.mjs|scripts/pullfrog-command-check.test.mjs|.github/workflows/*|.github/dependabot.yml)
      add pullfrog
      add contracts
      return
      ;;
    scripts/frontend-api-contract-test.mjs|scripts/frontend-modules-test.mjs|scripts/frontend-state-test.mjs|scripts/frontend-state-harness.mjs|scripts/frontend-state-tests/*|scripts/frontend-test-assert.mjs|scripts/frontend-test-loader.mjs|scripts/frontend-contrast-test.mjs|scripts/frontend-warmup-test.mjs|scripts/frontend-sr-only-test.mjs|scripts/package-webui.mjs|scripts/package-webui-test.mjs|scripts/administration-state-test.mjs|scripts/require-host-eslint-node.sh|tools/eslint/*|tools/eslint-web-selftest.sh)
      add frontend
      return
      ;;
    crates/integration-tests/tests/remote_database_smoke.rs|crates/integration-tests/tests/guild_store_smoke.rs)
      add fmt
      add dylint
      add remote-database
      # The argument-count and scalar-prefix scans read these files. Skipping
      # boundaries here lets a stale allow or chars().take land, then fail the
      # next full boundaries run.
      add boundaries
      return
      ;;
  esac
  case "$top" in
    vendor)
      all_rust
      ;;
    src)
      core_consumers
      ;;
    migrations)
      core_consumers
      ;;
    frontend)
      # Default API embed-ui compiles these files with include_str!. The API
      # built without that feature cannot observe them.
      add frontend
      add_api_embed
      ;;
    docs)
      add contracts
      ;;
    crates)
      local crate="${path#crates/}"
      crate="${crate%%/*}"
      case "$crate" in
        api) add fmt; add dylint; add_api; add boundaries; add_integration ;;
        bot) add fmt; add dylint; add_bot; add boundaries; add_integration; bot_consumers ;;
        runtime) add fmt; add dylint; add_runtime; add boundaries; runtime_consumers ;;
        updater) add fmt; add dylint; add_updater; updater_consumers ;;
        integration-tests) add fmt; add dylint; add_integration; add boundaries ;;
        *) all_groups "unclassified path: $path" ;;
      esac
      ;;
    *)
      case "$path" in
        *.md|LICENSE|Makefile|config.example.toml) add contracts ;;
        *) all_groups "unclassified path: $path" ;;
      esac
      ;;
  esac
}

prove_diff() {
  local base="${JMODGUARD_DIFF_BASE:-}" head="${JMODGUARD_DIFF_HEAD:-}"
  case "${GITHUB_EVENT_NAME:-}" in
    schedule|workflow_dispatch) return 1 ;;
    push) [ "${GITHUB_REF_TYPE:-}" != tag ] || return 1 ;;
  esac
  [[ "$base" =~ ^[0-9a-f]{40}$ && "$head" =~ ^[0-9a-f]{40}$ ]] || return 1
  git cat-file -e "${base}^{commit}" 2>/dev/null || return 1
  git cat-file -e "${head}^{commit}" 2>/dev/null || return 1
  if [ "${JMODGUARD_REQUIRE_DESCENDANT:-0}" = 1 ]; then
    git merge-base --is-ancestor "$base" "$head" 2>/dev/null || return 1
  fi
  case "${GITHUB_EVENT_NAME:-}" in
    pull_request)
      base="$(git merge-base "$base" "$head")" || return 1
      echo "select-checks: full PR diff $base..$head" >&2 ;;
    push|merge_group)
      if [ "${JMODGUARD_REQUIRE_DESCENDANT:-0}" = 1 ]; then
        echo "select-checks: validated ancestor diff $base..$head" >&2
      else
        echo "select-checks: complete event diff $base..$head" >&2
      fi ;;
    *) return 1 ;;
  esac
  # Rename detection would hide the old path; treat a rename as delete + add.
  # NUL separators also preserve unusual filenames without skipping a surface.
  git diff --no-renames --name-only -z "$base" "$head"
}

add contracts
names="$(mktemp)"
trap 'rm -f "$names"' EXIT
if [ "${#files[@]}" -gt 0 ]; then
  printf '%s\0' "${files[@]}" >"$names"
elif ! prove_diff >"$names"; then
  all_groups "full validation requested or diff unavailable"
fi
if [ "$full" -eq 0 ]; then
  if [ ! -s "$names" ]; then
    # A proven empty diff needs only the always-reported contracts gate.
    echo 'select-checks: proven empty diff; contracts only' >&2
  else
    while IFS= read -r -d '' path; do
      classify "$path"
      [ "$full" -eq 1 ] && break
    done <"$names"
  fi
fi

# api-clippy covers default and --no-default-features clippy, subsuming api-embed-clippy.
case " ${selected} " in
  *" api-clippy "*) drop api-embed-clippy ;;
esac

# integration runs dual_process_smoke, which builds both default-feature service binaries.
case " ${selected} " in
  *" integration "*)
    drop api-build
    drop bot-build
    ;;
esac

# cargo deny / cargo audit stay on every plan that compiles or publishes Rust.
ensure_supply_chain() {
  local group
  for group in fmt dylint api-clippy api-embed-clippy api-test api-no-default api-build bot-clippy bot-test bot-build runtime-clippy runtime updater-clippy updater core-clippy core integration-clippy integration boundaries remote-database publish-tests bootstrap; do
    case " ${selected} " in
      *" ${group} "*) add supply-chain; return ;;
    esac
  done
}
ensure_supply_chain
echo "select-checks: selected:${selected}" >&2

if [ "$mode" = socket ]; then
  if [ "$full" -eq 1 ] || [ "$dependency_scan" -eq 1 ]; then
    echo true
  else
    echo false
  fi
  exit 0
fi

if [ "$mode" = "plan" ]; then
  for group in "${groups[@]}"; do
    case " ${selected} " in
      *" ${group} "*) printf '%s\n' "$group" ;;
    esac
  done
  exit 0
fi

# Reuse the selected check targets; Cargo also compiles their dependencies.
# Remote DB has both integration-test binaries and one root-library test.
# Empty scope means the full workspace for global/tooling/fallback plans.
dylint_packages=""
if [ "$dylint_full" -eq 0 ]; then
  lint_targets="$selected"
  # API unit tests call bot code. Runtime consumers have binary/unit-test
  # targets that compiling them only as dependencies would not check.
  case " $selected " in *" bot-test "*) lint_targets="$lint_targets api-test" ;; esac
  case " $selected " in *" runtime "*) lint_targets="$lint_targets api-test bot-test updater" ;; esac
  for group in api-test bot-test runtime updater core integration; do
    wanted=0
    case " ${lint_targets} " in *" $group "*) wanted=1 ;; esac
    case "$group" in
      core|integration)
        case " ${selected} " in *" remote-database "*) wanted=1 ;; esac ;;
    esac
    if [ "$wanted" -eq 1 ]; then
      package="jmodguard-${group}"
      case "$group" in
        api-test) package=jmodguard-api ;;
        bot-test) package=jmodguard-bot ;;
        core) package=jmodguard ;;
        integration) package=jmodguard-integration-tests ;;
      esac
      dylint_packages="${dylint_packages:+$dylint_packages }$package"
    fi
  done
fi

# Balance the measured Rust, frontend, and remote-database work across runners
# while keeping total concurrent jobs within GitHub's 20-job public limit.
SELECTED="$selected" LINT_PACKAGES="$dylint_packages" DYLINT_FULL="$dylint_full" node --input-type=module - <<'JS'
const selected = new Set(process.env.SELECTED.trim().split(/\s+/));
const dylintPackages = process.env.LINT_PACKAGES || "";
const dylintFull = process.env.DYLINT_FULL === "1";
const nonRustGroups = new Set(["contracts", "frontend", "publish-tests", "bootstrap", "pullfrog", "boundaries"]);
const dylintNeedsWebui = !dylintPackages
  || dylintPackages.split(/\s+/).some(pkg => pkg === "jmodguard-api" || pkg === "jmodguard-integration-tests");

const laneSpecs = [
  {
    lane: "quick",
    candidates: ["contracts", "fmt", "publish-tests", "bootstrap", "pullfrog", "runner-tests"],
    needNode: () => true,
    needBun: groups => groups.includes("publish-tests") || groups.includes("pullfrog"),
    fullHistory: true,
    saveRustCache: false,
  },
  {
    lane: "frontend-lint",
    candidates: ["frontend"],
    needNode: () => true,
    needBun: () => true,
    fullHistory: true,
    saveRustCache: false,
    frontendMode: "lint",
  },
  {
    lane: "frontend-state-1",
    candidates: ["frontend"],
    needNode: () => true,
    needBun: () => true,
    fullHistory: false,
    saveRustCache: false,
    frontendMode: "state",
    frontendStateShards: "1/4,2/4",
  },
  {
    lane: "frontend-state-2",
    candidates: ["frontend"],
    needNode: () => true,
    needBun: () => true,
    fullHistory: false,
    saveRustCache: false,
    frontendMode: "state",
    frontendStateShards: "3/4,4/4",
  },
  {
    lane: "rust-clippy-services",
    candidates: ["api-clippy", "api-embed-clippy", "bot-clippy", "integration-clippy"],
    needNode: groups => groups.some(g => g === "api-clippy" || g === "api-embed-clippy" || g === "integration-clippy"),
    needBun: groups => groups.some(g => g === "api-clippy" || g === "api-embed-clippy" || g === "integration-clippy"),
    fullHistory: false,
    saveRustCache: true,
  },
  {
    lane: "rust-clippy-core",
    candidates: ["core-clippy", "runtime-clippy", "updater-clippy", "boundaries"],
    needNode: () => false,
    needBun: () => false,
    fullHistory: false,
    saveRustCache: true,
  },
  {
    lane: "rust-api",
    candidates: ["api-test"],
    needNode: () => true,
    needBun: () => true,
    fullHistory: false,
    saveRustCache: true,
  },
  {
    lane: "rust-api-no-default",
    candidates: ["api-no-default"],
    needNode: () => false,
    needBun: () => false,
    fullHistory: false,
    saveRustCache: true,
  },
  {
    lane: "rust-bot-1",
    candidates: ["bot-test"],
    needNode: () => false,
    needBun: () => false,
    fullHistory: false,
    saveRustCache: true,
    nextestPartition: "hash:1/2",
  },
  {
    lane: "rust-bot-2",
    candidates: ["bot-test"],
    needNode: () => false,
    needBun: () => false,
    fullHistory: false,
    saveRustCache: false,
    nextestPartition: "hash:2/2",
    skipDoctests: true,
  },
  {
    lane: "rust-integration",
    candidates: ["integration", "api-build", "bot-build"],
    needNode: groups => groups.includes("integration") || groups.includes("api-build"),
    needBun: groups => groups.includes("integration") || groups.includes("api-build"),
    fullHistory: false,
    saveRustCache: true,
  },
  {
    lane: "rust-updater",
    candidates: ["runtime", "updater"],
    needNode: () => false,
    needBun: () => false,
    fullHistory: false,
    saveRustCache: true,
  },
  {
    lane: "rust-core-1",
    candidates: ["core"],
    needNode: () => false,
    needBun: () => false,
    fullHistory: false,
    saveRustCache: true,
    rustTestScope: "lib",
    nextestPartition: "hash:1/2",
    skipDoctests: true,
  },
  {
    lane: "rust-core-2",
    candidates: ["core"],
    needNode: () => false,
    needBun: () => false,
    fullHistory: false,
    saveRustCache: false,
    rustTestScope: "lib",
    nextestPartition: "hash:2/2",
    skipDoctests: true,
  },
  {
    lane: "rust-core-tests",
    candidates: ["core"],
    needNode: () => false,
    needBun: () => false,
    fullHistory: false,
    saveRustCache: false,
    rustTestScope: "tests-and-doc",
  },
  {
    lane: "dylint",
    candidates: ["dylint"],
    needNode: () => true,
    needBun: () => dylintNeedsWebui,
    fullHistory: true,
    saveRustCache: true,
    dylintRunFixtures: dylintFull,
  },
  {
    lane: "supply-chain",
    candidates: ["supply-chain"],
    needNode: () => false,
    needBun: () => false,
    fullHistory: false,
    saveRustCache: true,
  },
  {
    lane: "remote-database-integration",
    candidates: ["remote-database"],
    needNode: () => true,
    needBun: () => true,
    fullHistory: false,
    saveRustCache: true,
    remoteTargets: "remote_database_smoke guild_store_smoke",
  },
  {
    lane: "remote-database-bunny",
    candidates: ["remote-database"],
    needNode: () => false,
    needBun: () => false,
    fullHistory: false,
    saveRustCache: false,
    remoteTargets: "bunny_evidence",
  },
];

const cacheBucket = lane =>
  lane.startsWith("rust-") ? "rust" :
  lane.startsWith("remote-database") ? "remote-database" :
  lane;

// Designate at most one saver per Swatinem/rust-cache shared-key bucket so
// concurrent lanes on main pushes/schedules do not race on the same key.
const cacheSaverPriority = {
  rust: [
    "rust-integration",
    "rust-core-1",
    "rust-bot-1",
    "rust-api",
    "rust-updater",
    "rust-api-no-default",
    "rust-clippy-services",
    "rust-clippy-core",
  ],
  "remote-database": [
    "remote-database-integration",
    "remote-database-bunny",
  ],
};

const include = laneSpecs.flatMap(spec => {
  const groups = spec.candidates.filter(group => selected.has(group));
  if (!groups.length) return [];
  const rust = groups.some(group => !nonRustGroups.has(group));
  return [{
    lane: spec.lane,
    groups: groups.join(" "),
    rust,
    need_node: spec.needNode(groups),
    need_bun: spec.needBun(groups),
    fetch_depth: spec.fullHistory ? 0 : 1,
    save_rust_cache: false,
    _canSave: rust && spec.saveRustCache,
    timeout: spec.lane === "dylint" || spec.lane.startsWith("rust-") ? 90 : spec.lane.startsWith("remote-database") ? 45 : 30,
    dylint_packages: spec.lane === "dylint" ? dylintPackages : "",
    dylint_run_fixtures: spec.dylintRunFixtures ? "1" : "0",
    rust_test_scope: spec.rustTestScope ?? "",
    nextest_partition: spec.nextestPartition ?? "",
    skip_doctests: spec.skipDoctests ? "1" : "0",
    frontend_mode: spec.frontendMode ?? "",
    frontend_state_shards: spec.frontendStateShards ?? "",
    remote_targets: spec.remoteTargets ?? "",
  }];
});
const cacheWinners = new Map();
for (const entry of include) {
  if (!entry._canSave) continue;
  const bucket = cacheBucket(entry.lane);
  const priority = cacheSaverPriority[bucket];
  const rank = priority ? priority.indexOf(entry.lane) : 0;
  const current = cacheWinners.get(bucket);
  if (!current || (rank !== -1 && (current.rank === -1 || rank < current.rank))) {
    cacheWinners.set(bucket, { entry, rank });
  }
}
for (const { entry } of cacheWinners.values()) {
  entry.save_rust_cache = true;
}
for (const entry of include) {
  delete entry._canSave;
}
console.log(JSON.stringify({ include }));
JS
