#!/usr/bin/env bash
# Guard Dependabot YAML and the operator-copy contract for version updates.
set -euo pipefail

root="$(git rev-parse --show-toplevel)"
cd "$root"

fail() {
  echo "dependabot-config-test: $*" >&2
  exit 1
}

require_contains() {
  local path="$1"
  local needle="$2"
  grep -Fq -- "$needle" "$root/$path" || fail "missing in $path: $needle"
}

require_line() {
  local path="$1"
  local line="$2"
  grep -Fxq -- "$line" "$root/$path" || fail "missing line in $path: $line"
}

require_missing_key_skip() {
  local path="$1"
  # The missing-key exit must be inside its guard and before the first scan.
  awk '
    $0 == "          if [ -z \"$SOCKET_SECURITY_API_KEY\" ]; then" && !guard { guard = NR; inside = 1; next }
    inside && $0 == "            exit 0" { skip = NR; next }
    inside && $0 == "          fi" { end = NR; inside = 0; next }
    $0 == "          socketcli \\" && !scan { scan = NR }
    END { exit !(guard && skip > guard && end > skip && scan > end) }
  ' "$root/$path" || fail "missing-key guard must exit 0 before socketcli in $path"
}

require_absent() {
  local path="$1"
  local needle="$2"
  if grep -Fq -- "$needle" "$root/$path"; then
    fail "forbidden in $path: $needle"
  fi
}

yaml=".github/dependabot.yml"
development="development.md"
ci="docs/CI.md"
deploy="docs/DEPLOY-BUNNY.md"
preflight="scripts/ci-preflight.sh"

for needle in \
  "version: 2" \
  "package-ecosystem: cargo" \
  'directory: "/"' \
  "interval: weekly" \
  "open-pull-requests-limit: 5" \
  "cargo-minor-and-patch" \
  "- minor" \
  "- patch" \
  "dependency-name: libsql-sqlite3-parser"
do
  require_contains "$yaml" "$needle"
done

for needle in \
  "package-ecosystem: npm" \
  'directory: "/tools/eslint"' \
  "npm-minor-and-patch"
do
  require_contains "$yaml" "$needle"
done

require_absent "$yaml" "package-ecosystem: github-actions"
require_absent "$yaml" "package-ecosystem: docker"
require_absent "$yaml" '${{'
if [ -d "$root/.github/workflows" ]; then
  for required in test-cost.yml pullfrog.yml socket.yml ci.yml publish.yml mutants.yml; do
    if [ ! -f "$root/.github/workflows/$required" ]; then
      fail "missing .github/workflows/$required"
    fi
  done
  while IFS= read -r -d '' workflow; do
    case "$workflow" in
      "$root/.github/workflows/test-cost.yml"|"$root/.github/workflows/pullfrog.yml"|"$root/.github/workflows/socket.yml"|"$root/.github/workflows/ci.yml"|"$root/.github/workflows/publish.yml"|"$root/.github/workflows/mutants.yml") ;;
      *) fail "unrecognized workflow $workflow" ;;
    esac
  done < <(find "$root/.github/workflows" -mindepth 1 -maxdepth 1 -print0)
fi
report=".github/workflows/test-cost.yml"
require_line "$report" '  pull_request_target:'
require_line "$report" '  issue_comment:'
require_line "$report" '    types: [edited]'
require_contains "$report" 'github.event.comment.user.id == 41898282'
require_line "$report" '      group: test-cost-${{ github.event.number || github.event.issue.number }}'
require_line "$report" '    branches: [main]'
require_line "$report" '  pull-requests: write'
require_line "$report" '          persist-credentials: false'
require_line "$report" '        run: node scripts/check-test-flakes-comment.mjs'
require_absent "$report" 'ref:'
require_absent "$report" 'secrets.'
socket_workflow=".github/workflows/socket.yml"
for needle in \
  "name: socket-security-workflow" \
  "SOCKET_SECURITY_API_KEY" \
  "socketcli" \
  "--scm github" \
  "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1" \
  "--exit-code-on-api-error 0" \
  "persist-credentials: false" \
  "fetch-depth: 0" \
  "issues: write"
do
  require_contains "$socket_workflow" "$needle"
done
awk '
  /^      - / { install_step = ($0 == "      - name: Install Socket CLI") }
  install_step && $0 == "        run: pip install socketsecurity==2.13.0" { found = 1 }
  END { exit !found }
' "$root/$socket_workflow" || fail "Install Socket CLI must run pip install socketsecurity==2.13.0 in $socket_workflow"
require_line "$socket_workflow" '    types: [opened, synchronize, reopened]'
require_line "$socket_workflow" '    branches: [main]'
require_line "$socket_workflow" "          EVENT_ACTION: \${{ github.event_name == 'pull_request' && github.event.action == 'reopened' && 'synchronize' || '' }}"
require_missing_key_skip "$socket_workflow"
require_absent "$socket_workflow" "issue_comment:"
require_absent "$socket_workflow" "repo-is-public"
require_absent "$socket_workflow" "pull-requests: write"
require_contains "$socket_workflow" "head.repo.full_name == github.repository"
require_contains "$socket_workflow" "skipping the Socket scan"
require_contains "$socket_workflow" 'group: socket-scan-${{ github.ref }}'
require_contains "$socket_workflow" "cancel-in-progress: true"
# The exact ref-based group above cancels superseded scans. github.sha is valid
# in the diff's head binding and must not be banned throughout the workflow.
for doc in development.md docs/CI.md docs/DEPLOY-BUNNY.md docs/PULLFROG.md; do
  require_contains "$doc" "SOCKET_SECURITY_API_KEY"
  require_contains "$doc" "not stored in git."
  require_contains "$doc" "uploads discovered Cargo and npm manifests outside ignored paths to Socket"
  require_contains "$doc" "A new blocking alert can fail this check only when Socket compares a pull request change that touches a supported manifest."
  require_contains "$doc" "Push and full-report scans do not fail for alerts. Socket API errors do not fail this check."
  require_contains "$doc" "without a main baseline, Socket may treat existing dependencies as newly added."
done

for needle in \
  "Dependabot on self-hosted runners" \
  '`dependabot`' \
  "no GitHub Actions self-hosted runners" \
  "24 hours" \
  "GitHub Packages"
do
  require_contains "$yaml" "$needle"
done

for path in "$development" "$ci" "$deploy"; do
  require_contains "$path" "Dependabot"
done

require_contains "$development" "Actions → Dependabot Updates"
require_contains "$development" "Dependabot on self-hosted runners"
require_contains "$development" "24 hours"
require_contains "$development" "idle"
require_contains "$development" "no GitHub Actions self-hosted runners"
require_contains "$development" "bash scripts/dependabot-config-test.sh"
require_contains "$ci" "Actions → Dependabot Updates"
require_contains "$ci" "Dependabot on self-hosted"
require_contains "$ci" "no registered GitHub Actions self-hosted runners"
require_absent "$ci" "No Actions jobs should start for this repo."
require_contains "$deploy" "standard GitHub-hosted runners"
require_contains "$deploy" "Dependabot on self-hosted runners"
require_absent "$deploy" "still use GitHub-hosted"
require_absent "$deploy" "This repository has no GitHub Actions jobs"
require_contains "$preflight" "bash scripts/dependabot-config-test.sh"
require_contains "$preflight" "Shared selected GitHub Actions check groups"
require_contains "$preflight" "Dependabot Updates dynamic workflows are not CI"
require_contains "$preflight" "ensure_npm_prefix tools/eslint"
ensure_npm_body="$(awk '
  /^ensure_npm_prefix\(\) \{/ { grab = 1 }
  grab { print }
  grab && /^\}$/ { exit }
' "$root/$preflight")"
[[ "$ensure_npm_body" == *'npm audit --prefix "$prefix" --audit-level=high'* ]] \
  || fail "missing in $preflight ensure_npm_prefix: npm audit --prefix \"\$prefix\" --audit-level=high"
require_contains "$ci" "npm audit --prefix tools/eslint --audit-level=high"
require_contains "$development" "five open version-update PRs per ecosystem"

echo 'dependabot-config-test: ok'
