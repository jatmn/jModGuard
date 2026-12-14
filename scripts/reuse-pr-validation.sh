#!/usr/bin/env bash
# Decide whether an ordinary main push can reuse the CI run of the PR it merged.
# PR CI checks out the merge of the event base and the PR head and selects
# checks over merge-base(base, head)..head, recording those bindings and the
# tested tree as evidence. When that base is this push's previous main commit,
# the head is the merged PR head and the tested tree equals this push's tree
# (which equals merge-tree(before, head)), the PR run's selection covers every
# path in before..sha, so it ran the same or more checks on the same files with
# the same workflow and selector. Same-repository PRs only: a fork PR run uses
# a workflow the fork controls. Any doubt or error prints reused=false, and
# Publish then runs the full Validate.
set -euo pipefail

hex='^[0-9a-f]{40}$'
decided=0
scratch=""

decide() {
  if [[ "$1" == true ]]; then
    printf 'reused=true\nrun_id=%s\n' "$2" >>"$GITHUB_OUTPUT"
  else
    printf 'reused=false\n' >>"$GITHUB_OUTPUT"
  fi
  decided=1
}

summary() {
  printf '%s\n' "$1" >&2
  if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
    printf '%s\n' "$1" >>"$GITHUB_STEP_SUMMARY" || true
  fi
}

fallback() {
  summary "reuse-pr-validation: running full validation: $*"
  decide false
  exit 0
}

# Read-only API calls retry briefly: GitHub intermittently answers 5xx. A
# persistent failure still falls back to full validation.
gh_get() {
  local attempt
  for attempt in 1 2 3; do
    gh api "$1" && return 0
    [[ "$attempt" == 3 ]] || sleep "${JMODGUARD_REUSE_RETRY_DELAY:-2}"
  done
  return 1
}

# shellcheck disable=SC2317 # invoked through the EXIT trap
on_exit() {
  local status=$?
  [[ -z "$scratch" ]] || rm -rf "$scratch"
  if [[ "$decided" == 0 ]]; then
    summary "reuse-pr-validation: running full validation: unexpected failure (status $status)"
    printf 'reused=false\n' >>"$GITHUB_OUTPUT" || exit 1
    exit 0
  fi
}
trap on_exit EXIT

# Inputs arrive through the environment and stdin; never through the program text.
read -r -d '' json_program <<'JS' || true
const fs = require("node:fs");
const env = process.env;
const fail = message => { process.stderr.write(message + "\n"); process.exit(1); };
const isSha = value => typeof value === "string" && /^[0-9a-f]{40}$/.test(value);
if (env.JSON_MODE === "subset") {
  // latin1 keeps every path byte distinct, including non-UTF-8 names.
  const read = file => fs.readFileSync(file, "latin1").split("\0").filter(Boolean);
  const covered = new Set(read(env.PR_PATHS));
  const missing = read(env.PUSH_PATHS).filter(path => !covered.has(path));
  if (missing.length) fail(`${missing.length} pushed path(s) are outside the PR diff, e.g. ${JSON.stringify(missing[0])}`);
  process.exit(0);
}
let data;
try {
  data = JSON.parse(fs.readFileSync(env.JSON_FILE || 0, "utf8"));
} catch {
  fail("unreadable JSON");
}
switch (env.JSON_MODE) {
  case "pulls": {
    if (!Array.isArray(data)) fail("pull request list is malformed");
    if (data.length >= 100) fail("too many pull requests list this commit");
    const merged = data.filter(pr => pr && pr.merged_at && pr.merge_commit_sha === env.SHA);
    if (merged.length !== 1) fail(`${merged.length} merged pull requests have merge commit ${env.SHA}`);
    const pr = merged[0];
    if (!Number.isSafeInteger(pr.number) || pr.number < 1 || !isSha(pr.head?.sha)) fail("pull request identity is malformed");
    if (pr.base?.ref !== "main") fail(`pull request #${pr.number} targets ${JSON.stringify(pr.base?.ref)}, not main`);
    const from = pr.head?.repo?.full_name;
    if (from !== env.REPO) fail(`pull request #${pr.number} comes from ${from ? JSON.stringify(from) : "a deleted repository"}`);
    const ref = pr.head?.ref;
    if (typeof ref !== "string" || !/^[A-Za-z0-9._\/-]+$/.test(ref)) fail(`pull request #${pr.number} head branch is malformed`);
    console.log(`${pr.number} ${pr.head.sha} ${ref}`);
    break;
  }
  case "branch-pulls": {
    // Every PR ever opened from this branch; only the merged one may exist.
    if (!Array.isArray(data)) fail("branch pull request list is malformed");
    if (data.length >= 100) fail("too many pull requests use this branch");
    const others = data.filter(pr => pr?.number !== Number(env.NUMBER));
    if (others.length || data.length !== 1) fail(`branch has ${data.length} pull request(s), not only #${env.NUMBER}`);
    break;
  }
  case "timeline": {
    if (!Array.isArray(data)) fail("timeline is malformed");
    if (data.length >= 100) fail("timeline is too long to check in one page");
    // Manual retargets (base_ref_changed) and GitHub's automatic stacked-PR
    // retargets (automatic_base_change_succeeded/failed) both count.
    if (data.some(event => typeof event?.event !== "string" || /base_(?:ref_)?change/.test(event.event))) {
      fail(`pull request #${env.NUMBER} changed its base branch`);
    }
    break;
  }
  case "runs": {
    const runs = data?.workflow_runs;
    if (!Array.isArray(runs)) fail("workflow run list is malformed");
    runs
      .filter(run => run && Number.isSafeInteger(run.id) && run.id > 0 && run.head_sha === env.HEAD &&
        run.status === "completed" && run.conclusion === "success" && run.event === "pull_request" &&
        run.path === ".github/workflows/ci.yml" && run.head_repository?.full_name === env.REPO &&
        run.head_branch === env.HEAD_REF)
      .sort((a, b) => String(b.created_at).localeCompare(String(a.created_at)) || b.id - a.id)
      .forEach(run => console.log(run.id));
    break;
  }
  case "edit-runs": {
    const runs = data?.workflow_runs;
    if (!Array.isArray(runs)) fail("workflow run list is malformed");
    const codeTitle = `Validate PR #${env.PR_NUMBER}: `;
    const editTitle = `Check description edit for PR #${env.PR_NUMBER}`;
    const candidates = runs.filter(run => Number.isSafeInteger(run?.id) && run.id > 0 &&
      Number.isSafeInteger(run.run_number) && run.run_number < Number(env.GITHUB_RUN_NUMBER) &&
      run.event === "pull_request" && run.path === ".github/workflows/ci.yml" &&
      run.head_sha === env.HEAD && run.head_repository?.full_name === env.REPO &&
      (run.display_title?.startsWith(codeTitle) ||
        (run.display_title === editTitle && run.status === "completed")) &&
      run.pull_requests?.some(pr => pr.number === Number(env.PR_NUMBER) &&
        pr.head?.sha === env.HEAD && pr.base?.sha === env.BEFORE))
      .sort((a, b) => b.run_number - a.run_number);
    for (const run of candidates) {
      console.log(run.id, run.display_title === editTitle ? "edit" : "code");
    }
    break;
  }
  case "jobs": {
    const jobs = data?.jobs;
    if (!Array.isArray(jobs)) fail("job list is malformed");
    const gate = jobs.filter(job => job?.name === "CI passed");
    if (gate.length !== 1) fail(`run has ${gate.length} "CI passed" jobs`);
    if (gate[0].status !== "completed" || gate[0].conclusion !== "success") {
      fail(`"CI passed" is ${gate[0].status}/${gate[0].conclusion}`);
    }
    break;
  }
  case "evidence": {
    const expected = { schema: 1, event: "pull_request", tree: env.TREE, diff_base: env.BEFORE, diff_head: env.HEAD };
    for (const [key, value] of Object.entries(expected)) {
      if (data?.[key] !== value) fail(`evidence ${key} ${JSON.stringify(data?.[key])} is not ${JSON.stringify(value)}`);
    }
    if (!isSha(data.sha)) fail("evidence sha is malformed");
    break;
  }
  default:
    fail("unknown mode");
}
JS

repo="${GITHUB_REPOSITORY:-}"
sha="${GITHUB_SHA:-}"
before="${JMODGUARD_PUSH_BEFORE:-}"

if [[ "${JMODGUARD_REUSE_PR_EDIT:-}" == 1 ]]; then
  before="${JMODGUARD_PR_BASE:-}"
  head="${JMODGUARD_PR_HEAD:-}"
  [[ "${GITHUB_EVENT_NAME:-}" == pull_request && "${GITHUB_REF:-}" =~ ^refs/pull/([1-9][0-9]*)/merge$ ]] \
    || fallback "not a pull request merge checkout"
  number="${BASH_REMATCH[1]}"
  [[ "$repo" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ && "$sha" =~ $hex && "$before" =~ $hex && "$head" =~ $hex ]] \
    || fallback "invalid PR repository or revision"
  tree="$(git rev-parse --verify "${sha}^{tree}")" || fallback "cannot read tested tree"
  [[ "$(git rev-parse HEAD)" == "$sha" ]] || fallback "checkout is not the event merge commit"
  runs="$(gh_get "repos/$repo/actions/workflows/ci.yml/runs?event=pull_request&head_sha=$head&per_page=100")" \
    || fallback "cannot list earlier CI runs"
  candidates="$(JSON_MODE=edit-runs REPO="$repo" PR_NUMBER="$number" BEFORE="$before" HEAD="$head" node -e "$json_program" <<<"$runs")" \
    || fallback "cannot identify earlier CI runs"
  id=""
  while read -r candidate kind; do
    [[ -n "$candidate" ]] || continue
    if [[ "$kind" == edit ]]; then
      # Contracts-only edits never publish full-validation evidence.
      artifacts="$(gh_get "repos/$repo/actions/runs/$candidate/artifacts?name=ci-validated-tree")" \
        || fallback "cannot list evidence for CI run $candidate"
      count="$(jq -er '.total_count | numbers' <<<"$artifacts")" \
        || fallback "cannot read evidence count for CI run $candidate"
      [[ "$count" != 0 ]] || continue
    fi
    id="$candidate"
    break
  done <<<"$candidates"
  [[ -n "$id" ]] || fallback "no earlier full validation for this PR and base"
  # An edit can arrive while the code run is executing. It stays in its own
  # concurrency group and uses that run's result once it has settled.
  deadline=$((SECONDS + 720))
  while :; do
    run="$(gh_get "repos/$repo/actions/runs/$id")" || fallback "cannot read CI run $id"
    [[ "$(jq -r .status <<<"$run")" != completed ]] || break
    (( SECONDS < deadline )) || fallback "CI run $id is still in progress"
    sleep "${JMODGUARD_REUSE_POLL_DELAY:-5}"
  done
  [[ "$(jq -r .conclusion <<<"$run")" == success ]] || fallback "CI run $id did not pass"
  jobs="$(gh_get "repos/$repo/actions/runs/$id/jobs?filter=latest&per_page=100")" || fallback "cannot list CI jobs for run $id"
  JSON_MODE='jobs' node -e "$json_program" <<<"$jobs" || fallback "CI passed did not succeed on run $id"
  scratch="$(mktemp -d)"
  gh run download "$id" --repo "$repo" --name ci-validated-tree --dir "$scratch" >&2 \
    || fallback "CI run $id has no tested-tree evidence"
  JSON_MODE=evidence JSON_FILE="$scratch/evidence.json" TREE="$tree" BEFORE="$before" HEAD="$head" node -e "$json_program" \
    || fallback "CI run $id tested different inputs"
  decide true "$id"
  summary "reuse-pr-validation: reusing PR #$number CI run $id for tree $tree after a description edit"
  exit 0
fi

[[ "${GITHUB_EVENT_NAME:-}" == push ]] || fallback "event ${GITHUB_EVENT_NAME:-unset} is not a push"
[[ "${GITHUB_REF:-}" == refs/heads/main ]] || fallback "ref ${GITHUB_REF:-unset} is not refs/heads/main"
[[ "${JMODGUARD_PUSH_FORCED:-}" == false ]] || fallback "push is forced or unknown (forced=${JMODGUARD_PUSH_FORCED:-unset})"
[[ "$repo" =~ ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$ ]] || fallback "repository ${repo:-unset} is malformed"
[[ "$sha" =~ $hex ]] || fallback "pushed commit ${sha:-unset} is not a full SHA"
[[ "$before" =~ $hex && "$before" != 0000000000000000000000000000000000000000 ]] \
  || fallback "previous main commit ${before:-unset} is not a full SHA"
git cat-file -e "${sha}^{commit}" 2>/dev/null || fallback "pushed commit $sha is missing"
git cat-file -e "${before}^{commit}" 2>/dev/null || fallback "previous main commit $before is missing"
git merge-base --is-ancestor "$before" "$sha" 2>/dev/null || fallback "$before is not an ancestor of $sha"
tree="$(git rev-parse --verify --quiet "${sha}^{tree}")" || fallback "cannot read the tree of $sha"

pulls="$(gh_get "repos/$repo/commits/$sha/pulls?per_page=100")" || fallback "cannot list pull requests for $sha"
pr="$(JSON_MODE="pulls" SHA="$sha" REPO="$repo" node -e "$json_program" <<<"$pulls")" || fallback "no single same-repository main PR merged as $sha"
read -r number head head_ref <<<"$pr"
[[ "$number" =~ ^[1-9][0-9]*$ && "$head" =~ $hex && -n "$head_ref" ]] || fallback "pull request identity is malformed"

# A run executes the workflow of its PR's merge commit, and the run API keeps no
# PR association after merge. Bind runs to this PR through its head branch:
# that branch must only ever have had this PR, and its base must never have
# changed, so every PR run on it tested a merge into main.
branch_pulls="$(gh_get "repos/$repo/pulls?head=${repo%%/*}:$head_ref&state=all&per_page=100")" \
  || fallback "cannot list pull requests for branch $head_ref"
JSON_MODE="branch-pulls" NUMBER="$number" node -e "$json_program" <<<"$branch_pulls" \
  || fallback "branch $head_ref is not used only by PR #$number"
timeline="$(gh_get "repos/$repo/issues/$number/timeline?per_page=100")" \
  || fallback "cannot read the timeline of PR #$number"
JSON_MODE="timeline" NUMBER="$number" node -e "$json_program" <<<"$timeline" \
  || fallback "PR #$number base history is not provably main only"

git fetch --no-tags --quiet origin "refs/pull/$number/head" || fallback "cannot fetch refs/pull/$number/head"
fetched="$(git rev-parse --verify --quiet 'FETCH_HEAD^{commit}')" || fallback "cannot read refs/pull/$number/head"
[[ "$fetched" == "$head" ]] || fallback "refs/pull/$number/head is $fetched, not $head"
merged="$(git merge-tree --write-tree --no-messages "$before" "$head" 2>/dev/null)" \
  || fallback "merging PR #$number into $before conflicts or fails"
[[ "$merged" == "$tree" ]] || fallback "pushed tree $tree differs from the merge of PR #$number into $before ($merged)"

# Rename detection can move a PR edit to another path in the merged tree, so
# every pushed path must be one the PR selection saw.
scratch="$(mktemp -d)"
point="$(git merge-base "$before" "$head")" || fallback "no merge base for $before and $head"
git diff --no-renames --name-only -z "$point" "$head" >"$scratch/pr-paths" || fallback "cannot diff PR #$number"
git diff --no-renames --name-only -z "$before" "$sha" >"$scratch/push-paths" || fallback "cannot diff $before..$sha"
JSON_MODE="subset" PR_PATHS="$scratch/pr-paths" PUSH_PATHS="$scratch/push-paths" node -e "$json_program" \
  || fallback "PR #$number selection does not cover the pushed paths"

git diff --check "$before" "$sha" >/dev/null 2>&1 || fallback "whitespace check fails on $before..$sha"

runs="$(gh_get "repos/$repo/actions/workflows/ci.yml/runs?event=pull_request&head_sha=$head&status=success&per_page=100")" \
  || fallback "cannot list CI runs for $head"
run_ids="$(JSON_MODE="runs" HEAD="$head" HEAD_REF="$head_ref" REPO="$repo" node -e "$json_program" <<<"$runs")" \
  || fallback "cannot read CI runs for $head"
[[ -n "$run_ids" ]] || fallback "no successful same-repository PR CI run for $head"

for id in $run_ids; do
  [[ "$id" =~ ^[1-9][0-9]*$ ]] || continue
  if ! jobs="$(gh_get "repos/$repo/actions/runs/$id/jobs?filter=latest&per_page=100")"; then
    echo "reuse-pr-validation: run $id: cannot list jobs" >&2
    continue
  fi
  if ! JSON_MODE="jobs" node -e "$json_program" <<<"$jobs"; then
    echo "reuse-pr-validation: run $id: CI passed did not succeed" >&2
    continue
  fi
  dir="$scratch/run-$id"
  if ! gh run download "$id" --repo "$repo" --name ci-validated-tree --dir "$dir" >&2; then
    echo "reuse-pr-validation: run $id: evidence artifact is unavailable" >&2
    continue
  fi
  if ! JSON_MODE="evidence" JSON_FILE="$dir/evidence.json" TREE="$tree" BEFORE="$before" HEAD="$head" \
      node -e "$json_program"; then
    echo "reuse-pr-validation: run $id: evidence does not match this push" >&2
    continue
  fi
  decide true "$id"
  summary "reuse-pr-validation: reusing PR #$number CI run $id for tree $tree (base $before, head $head)"
  exit 0
done
fallback "no PR CI run for $head recorded matching evidence"
