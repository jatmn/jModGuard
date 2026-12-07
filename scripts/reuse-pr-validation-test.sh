#!/usr/bin/env bash
# Exercise PR-validation reuse with real Git merges and a simulated GitHub API.
# The gh stand-in serves pull request, run, job and artifact responses; it does
# not prove hosted API shapes, artifact retention or a GitHub-hosted run.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
script="$root/scripts/reuse-pr-validation.sh"
repo_name=jatmn/jModGuard
failures=0

fail() {
  echo "reuse-pr-validation-test: $*" >&2
  failures=$((failures + 1))
}

mkdir -p "$scratch/bin" "$scratch/api"
git init -q --bare "$scratch/origin.git"
git init -q -b main "$scratch/repo"
cd "$scratch/repo"
git config user.name 'Reuse fixture'
git config user.email 'reuse@example.invalid'
git config commit.gpgsign false
git remote add origin "$scratch/origin.git"

commit_file() {
  # commit_file PATH CONTENT MESSAGE
  mkdir -p "$(dirname "$1")"
  printf '%s\n' "$2" >"$1"
  git add "$1"
  git commit -qm "$3"
}

commit_file README.md base 'base'
commit_file docs/a.md a 'docs a'
base="$(git rev-parse HEAD)"

# Single-commit PR P1 (docs/b.md) from base.
git checkout -q -b p1 "$base"
commit_file docs/b.md b 'pr one'
p1="$(git rev-parse HEAD)"
# Multi-commit PR P2 for rebase merges.
git checkout -q -b p2 "$base"
commit_file docs/c.md c1 'pr two first'
commit_file docs/d.md d 'pr two second'
p2="$(git rev-parse HEAD)"
# PR P3 conflicts with a main edit of docs/a.md.
git checkout -q -b p3 "$base"
commit_file docs/a.md a-pr 'pr three'
p3="$(git rev-parse HEAD)"
# PR P4 edits a file that main renames; the rename-aware merge moves the edit.
git checkout -q -b p4 "$base"
commit_file docs/a.md 'a
pr four' 'pr four'
p4="$(git rev-parse HEAD)"

# PR P5 adds a file with trailing whitespace (push-range whitespace guard).
git checkout -q -b p5 "$base"
printf 'trailing \n' >docs/ws.md
git add docs/ws.md
git commit -qm 'pr five'
p5="$(git rev-parse HEAD)"
git checkout -q --detach "$base"
git merge -q --squash p5 >/dev/null 2>&1
git commit -qm 'squash pr five'
ws_squash="$(git rev-parse HEAD)"

# Squash merge of P1 directly onto base.
git checkout -q --detach "$base"
git merge -q --squash p1 >/dev/null 2>&1
git commit -qm 'squash pr one'
squash="$(git rev-parse HEAD)"
# A squash of P1 hand-edited before committing: its tree is not merge(base, P1).
git checkout -q --detach "$squash"
printf 'b edited at merge\n' >docs/b.md
git commit -qam 'squash pr one with an extra edit'
edited_squash="$(git rev-parse HEAD)"
# Merge commit (two parents) of P1 onto base.
git checkout -q --detach "$base"
git merge -q --no-ff -m 'merge pr one' p1
mergecommit="$(git rev-parse HEAD)"
# Rebase merge of P2: two new commits on base; the push covers both.
git checkout -q --detach "$base"
git cherry-pick "$(git rev-parse p2~1)" "$p2" >/dev/null
rebased="$(git rev-parse HEAD)"
# Main moved (other change) before P1 was squashed on top: the push's before is
# the moved main, but P1's CI ran against base.
git checkout -q --detach "$base"
commit_file docs/other.md other 'other main change'
moved="$(git rev-parse HEAD)"
git merge -q --squash p1 >/dev/null 2>&1
git commit -qm 'squash pr one after main moved'
moved_squash="$(git rev-parse HEAD)"
# Main edits docs/a.md; P3 then conflicts with it. A hand-resolved merge commit
# exists but merge-tree cannot reproduce it cleanly.
git checkout -q --detach "$base"
commit_file docs/a.md a-main 'main edits a'
conflict_before="$(git rev-parse HEAD)"
git merge -q --no-ff -m 'merge pr three' p3 >/dev/null 2>&1 || true
printf 'resolved\n' >docs/a.md
git add docs/a.md
git commit -qm 'merge pr three (resolved)' >/dev/null
conflict_merge="$(git rev-parse HEAD)"
# Main renames docs/a.md, then P4 (edit of the old path) is merged cleanly.
git checkout -q --detach "$base"
git mv docs/a.md docs/renamed.md
git commit -qm 'rename a'
rename_before="$(git rev-parse HEAD)"
git merge -q --no-ff -m 'merge pr four' p4 >/dev/null
rename_merge="$(git rev-parse HEAD)"
git checkout -q --detach "$base"

for pr in 1 2 3 4 5; do
  git push -q origin "p$pr:refs/pull/$pr/head"
done
git push -q origin "$base:refs/heads/main"

cat >"$scratch/bin/gh" <<'SH'
#!/usr/bin/env bash
# Simulated gh: serves files from $API_DIR; failure switches via environment.
set -euo pipefail
printf '%s\n' "$*" >>"$API_DIR/calls"
if [[ "$1" == api ]]; then
  [[ "${GH_FAIL:-}" != api ]] || exit 1
  if [[ "${GH_FAIL:-}" == api-once && ! -e "$API_DIR/failed-once" ]]; then
    : >"$API_DIR/failed-once"
    echo 'gh: Server Error (HTTP 502)' >&2
    exit 1
  fi
  case "$2" in
    */commits/*/pulls*) file=pulls.json ;;
    */pulls\?head=*) file=branch-pulls.json ;;
    */issues/*/timeline*) file=timeline.json ;;
    */actions/workflows/ci.yml/runs\?*) file=runs.json ;;
    */actions/runs/*/jobs\?filter=latest*) id="${2#*/actions/runs/}"; file="jobs-${id%%/*}.json" ;;
    */actions/runs/*/artifacts\?name=ci-validated-tree) id="${2#*/actions/runs/}"; file="artifacts-${id%%/*}.json" ;;
    */actions/runs/*) file="run-${2##*/}.json" ;;
    *) echo "unexpected gh api $2" >&2; exit 2 ;;
  esac
  [[ -f "$API_DIR/$file" ]] || { echo "HTTP 404 for $2" >&2; exit 1; }
  cat "$API_DIR/$file"
elif [[ "$1 $2" == 'run download' ]]; then
  [[ "${GH_FAIL:-}" != download ]] || exit 1
  id="$3" name="" dir=""
  shift 3
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --name) name="$2"; shift 2 ;;
      --dir) dir="$2"; shift 2 ;;
      --repo) shift 2 ;;
      *) echo "unexpected download argument $1" >&2; exit 2 ;;
    esac
  done
  [[ "$name" == ci-validated-tree && -f "$API_DIR/evidence-$id.json" ]] || { echo 'no artifact matches' >&2; exit 1; }
  mkdir -p "$dir"
  cp "$API_DIR/evidence-$id.json" "$dir/evidence.json"
else
  echo "unexpected gh $*" >&2
  exit 2
fi
SH
chmod +x "$scratch/bin/gh"

# write_pulls JSON-ARRAY
write_pulls() { printf '%s\n' "$1" >"$scratch/api/pulls.json"; }
pr_json() {
  # pr_json NUMBER HEAD MERGE_SHA [BASE_REF] [HEAD_REPO] [MERGED_AT]
  local head_repo="${5-$repo_name}" merged_at="${6-2026-12-03T00:00:00Z}"
  local repo_json='null' merged_json='null'
  [[ -z "$head_repo" ]] || repo_json="{\"full_name\":\"$head_repo\"}"
  [[ -z "$merged_at" ]] || merged_json="\"$merged_at\""
  printf '{"number":%s,"merged_at":%s,"merge_commit_sha":"%s","base":{"ref":"%s"},"head":{"sha":"%s","ref":"pr-%s","repo":%s}}' \
    "$1" "$merged_json" "$3" "${4:-main}" "$2" "$1" "$repo_json"
}
run_json() {
  # run_json ID HEAD [HEAD_REPO] [PATH] [EVENT] [CONCLUSION] [CREATED] [HEAD_BRANCH]
  printf '{"id":%s,"head_sha":"%s","head_branch":"%s","status":"completed","conclusion":"%s","event":"%s","path":"%s","head_repository":{"full_name":"%s"},"created_at":"%s"}' \
    "$1" "$2" "${8:-$run_branch}" "${6:-success}" "${5:-pull_request}" "${4:-.github/workflows/ci.yml}" "${3:-$repo_name}" "${7:-2026-12-03T00:00:00Z}"
}
write_runs() { printf '{"total_count":0,"workflow_runs":[%s]}\n' "$1" >"$scratch/api/runs.json"; }
write_jobs() {
  # write_jobs ID CONCLUSION [GATE_NAME]
  printf '{"jobs":[{"name":"plan","status":"completed","conclusion":"success"},{"name":"%s","status":"completed","conclusion":"%s"}]}\n' \
    "${3:-CI passed}" "$2" >"$scratch/api/jobs-$1.json"
}
write_evidence() {
  # write_evidence ID TREE BASE HEAD [SCHEMA] [EVENT]
  printf '{"schema":%s,"event":"%s","sha":"%s","tree":"%s","diff_base":"%s","diff_head":"%s"}\n' \
    "${5:-1}" "${6:-pull_request}" "$(printf 'e%.0s' {1..40})" "$2" "$3" "$4" >"$scratch/api/evidence-$1.json"
}
tree_of() { git rev-parse "$1^{tree}"; }

write_branch_pulls() { printf '%s\n' "$1" >"$scratch/api/branch-pulls.json"; }
write_timeline() { printf '%s\n' "$1" >"$scratch/api/timeline.json"; }
run_branch='pr-1'

# setup_match PR HEAD SHA BEFORE: one consistent PR, run 501 with matching evidence.
setup_match() {
  rm -f "$scratch/api/"*.json
  run_branch="pr-$1"
  write_pulls "[$(pr_json "$1" "$2" "$3")]"
  write_branch_pulls "[$(pr_json "$1" "$2" "$3")]"
  write_timeline '[{"event":"committed"},{"event":"merged"}]'
  write_runs "$(run_json 501 "$2")"
  write_jobs 501 success
  write_evidence 501 "$(tree_of "$3")" "$4" "$2"
}

# check NAME EXPECTED(true:RUN|false) SHA BEFORE REASON [VAR=VALUE...]
# REASON is a fixed string the script must print to stderr for this decision,
# so each case proves the intended check decided it.
check() {
  local name="$1" expected="$2" sha="$3" before="$4" reason="$5"
  shift 5
  local out="$scratch/out" summary="$scratch/summary" err="$scratch/err" status=0
  : >"$out"; : >"$summary"; : >"$scratch/api/calls"; rm -f "$scratch/api/failed-once"
  git checkout -q --detach "$sha"
  env PATH="$scratch/bin:$PATH" API_DIR="$scratch/api" \
    GITHUB_OUTPUT="$out" GITHUB_STEP_SUMMARY="$summary" GITHUB_REPOSITORY="$repo_name" \
    GITHUB_EVENT_NAME=push GITHUB_REF=refs/heads/main GITHUB_SHA="$sha" \
    JMODGUARD_PUSH_BEFORE="$before" JMODGUARD_PUSH_FORCED=false GH_FAIL= JMODGUARD_REUSE_RETRY_DELAY=0 \
    "$@" bash "$script" >/dev/null 2>"$err" || status=$?
  local want
  if [[ "$expected" == true:* ]]; then
    want="$(printf 'reused=true\nrun_id=%s' "${expected#true:}")"
  else
    want='reused=false'
  fi
  if [[ "$status" != 0 ]]; then
    fail "$name: exited $status: $(cat "$err")"
  elif [[ "$(cat "$out")" != "$want" ]]; then
    fail "$name: expected [$want], got [$(cat "$out")]; stderr: $(cat "$err")"
  elif ! grep -Fq -- "$reason" "$err"; then
    fail "$name: expected reason [$reason]; stderr: $(cat "$err")"
  elif [[ "$want" == reused=false ]] && ! grep -q 'running full validation' "$summary"; then
    fail "$name: fallback reason missing from the step summary"
  else
    echo "ok - $name: ${want//$'\n'/ }; $(tail -n 1 "$err")"
  fi
}

squash_tree="$(tree_of "$squash")"

setup_match 1 "$p1" "$squash" "$base"
check 'squash merge' true:501 "$squash" "$base" 'reusing PR #1 CI run 501'

setup_match 1 "$p1" "$mergecommit" "$base"
check 'merge commit with two parents' true:501 "$mergecommit" "$base" 'reusing PR #1 CI run 501'

setup_match 2 "$p2" "$rebased" "$base"
check 'rebase merge of two commits' true:501 "$rebased" "$base" 'reusing PR #2 CI run 501'

# The newest matching run wins; an older run with stale evidence is not needed.
setup_match 1 "$p1" "$squash" "$base"
write_runs "$(run_json 400 "$p1" "" "" "" "" 2026-12-01T00:00:00Z),$(run_json 501 "$p1")"
write_jobs 400 success
write_evidence 400 "$squash_tree" "$moved" "$p1"
check 'newest matching run is selected' true:501 "$squash" "$base" 'reusing PR #1 CI run 501'
# An unusable newest run falls through to an older one that matches.
write_evidence 501 "$squash_tree" "$moved" "$p1"
write_evidence 400 "$squash_tree" "$base" "$p1"
check 'older run with matching evidence after a stale newer run' true:400 "$squash" "$base" 'run 501: evidence does not match'

# Only the local merge-tree check catches evidence that names a tree the merge
# of this PR head into the previous main commit does not produce.
setup_match 1 "$p1" "$edited_squash" "$base"
check 'pushed tree differs from the merge (evidence claims it)' false "$edited_squash" "$base" 'differs from the merge of PR #1'

setup_match 1 "$p1" "$moved_squash" "$moved"
write_evidence 501 "$squash_tree" "$base" "$p1"
check 'main moved before squash (PR CI tested another tree and base)' false "$moved_squash" "$moved" 'evidence tree'

setup_match 1 "$p1" "$squash" "$base"
write_evidence 501 "$squash_tree" "$moved" "$p1"
check 'evidence diff_base differs from before' false "$squash" "$base" 'evidence diff_base'

setup_match 1 "$p1" "$squash" "$base"
write_evidence 501 "$(tree_of "$moved_squash")" "$base" "$p1"
check 'evidence tree differs' false "$squash" "$base" 'evidence tree'

setup_match 1 "$p1" "$squash" "$base"
write_evidence 501 "$squash_tree" "$base" "$p2"
check 'evidence head differs' false "$squash" "$base" 'evidence diff_head'

setup_match 1 "$p1" "$squash" "$base"
write_evidence 501 "$squash_tree" "$base" "$p1" 2
check 'evidence schema differs' false "$squash" "$base" 'evidence schema'

setup_match 1 "$p1" "$squash" "$base"
write_evidence 501 "$squash_tree" "$base" "$p1" 1 push
check 'evidence event differs' false "$squash" "$base" 'evidence event'

setup_match 1 "$p1" "$squash" "$base"
printf 'not json\n' >"$scratch/api/evidence-501.json"
check 'evidence is unreadable' false "$squash" "$base" 'unreadable JSON'

setup_match 1 "$p1" "$squash" "$base"
write_pulls "[$(pr_json 1 "$p1" "$squash" main fork/jModGuard)]"
check 'fork head repository' false "$squash" "$base" 'comes from "fork/jModGuard"'

setup_match 1 "$p1" "$squash" "$base"
write_pulls "[$(pr_json 1 "$p1" "$squash" main '')]"
check 'deleted head repository' false "$squash" "$base" 'comes from a deleted repository'

setup_match 1 "$p1" "$squash" "$base"
write_runs "$(run_json 501 "$p1" fork/jModGuard)"
check 'run from a fork head repository' false "$squash" "$base" 'no successful same-repository PR CI run'

setup_match 1 "$p1" "$squash" "$base"
write_runs "$(run_json 501 "$p1" "" .github/workflows/other.yml)"
check 'run of another workflow file' false "$squash" "$base" 'no successful same-repository PR CI run'

setup_match 1 "$p1" "$squash" "$base"
write_runs "$(run_json 501 "$p1" "" "" push)"
check 'run from a push event' false "$squash" "$base" 'no successful same-repository PR CI run'

setup_match 1 "$p1" "$squash" "$base"
write_runs "$(run_json 501 "$p1" "" "" "" failure)"
check 'failed run' false "$squash" "$base" 'no successful same-repository PR CI run'

setup_match 1 "$p1" "$squash" "$base"
write_runs "$(run_json 501 "$p2")"
check 'run for another head' false "$squash" "$base" 'no successful same-repository PR CI run'

setup_match 1 "$p1" "$squash" "$base"
write_runs ''
check 'no candidate runs' false "$squash" "$base" 'no successful same-repository PR CI run'

setup_match 1 "$p1" "$squash" "$base"
write_pulls '[]'
check 'zero pull requests' false "$squash" "$base" '0 merged pull requests'

setup_match 1 "$p1" "$squash" "$base"
write_pulls "[$(pr_json 1 "$p1" "$squash"),$(pr_json 2 "$p1" "$squash")]"
check 'two qualifying pull requests' false "$squash" "$base" '2 merged pull requests'

setup_match 1 "$p1" "$squash" "$base"
write_pulls "[$(pr_json 1 "$p1" "$mergecommit")]"
check 'merge_commit_sha differs' false "$squash" "$base" '0 merged pull requests'

setup_match 1 "$p1" "$squash" "$base"
write_pulls "[$(pr_json 1 "$p1" "$squash" main "$repo_name" '')]"
check 'unmerged pull request' false "$squash" "$base" '0 merged pull requests'

setup_match 1 "$p1" "$squash" "$base"
write_pulls "[$(pr_json 1 "$p1" "$squash" release)]"
check 'pull request based on another branch' false "$squash" "$base" 'targets "release", not main'

setup_match 1 "$p1" "$squash" "$base"
write_pulls "[$(pr_json 1 "$p2" "$squash")]"
check 'PR head ref differs from the API head' false "$squash" "$base" 'refs/pull/1/head is'

setup_match 9 "$p1" "$squash" "$base"
check 'PR head ref cannot be fetched' false "$squash" "$base" 'cannot fetch refs/pull/9/head'

setup_match 1 "$p1" "$squash" "$base"
write_jobs 501 failure
check 'CI passed failed in the latest attempt' false "$squash" "$base" '"CI passed" is completed/failure'

setup_match 1 "$p1" "$squash" "$base"
write_jobs 501 success 'CI passed (old name)'
check 'run without a CI passed job' false "$squash" "$base" 'run has 0 "CI passed" jobs'

setup_match 1 "$p1" "$squash" "$base"
rm "$scratch/api/jobs-501.json"
check 'job list unavailable' false "$squash" "$base" 'run 501: cannot list jobs'

setup_match 1 "$p1" "$squash" "$base"
check 'artifact download failure' false "$squash" "$base" 'run 501: evidence artifact is unavailable' GH_FAIL=download

setup_match 1 "$p1" "$squash" "$base"
rm "$scratch/api/evidence-501.json"
check 'artifact missing or expired' false "$squash" "$base" 'run 501: evidence artifact is unavailable'

setup_match 1 "$p1" "$squash" "$base"
check 'persistent gh api failure' false "$squash" "$base" 'cannot list pull requests' GH_FAIL=api
check 'transient gh api failure is retried' true:501 "$squash" "$base" 'reusing PR #1 CI run 501' GH_FAIL=api-once

setup_match 1 "$p1" "$squash" "$base"
check 'scheduled run' false "$squash" "$base" 'event schedule is not a push' GITHUB_EVENT_NAME=schedule
check 'manual dispatch' false "$squash" "$base" 'event workflow_dispatch is not a push' GITHUB_EVENT_NAME=workflow_dispatch
check 'tag push' false "$squash" "$base" 'ref refs/tags/v1.0.0 is not refs/heads/main' GITHUB_REF=refs/tags/v1.0.0
check 'other branch push' false "$squash" "$base" 'ref refs/heads/feature is not refs/heads/main' GITHUB_REF=refs/heads/feature
check 'forced push' false "$squash" "$base" 'forced=true' JMODGUARD_PUSH_FORCED=true
check 'unknown forced flag' false "$squash" "$base" 'forced=unset' JMODGUARD_PUSH_FORCED=
check 'zero before (new branch)' false "$squash" 0000000000000000000000000000000000000000 'is not a full SHA'
check 'abbreviated before' false "$squash" "${base:0:12}" 'is not a full SHA'
check 'missing before commit' false "$squash" "$(printf 'f%.0s' {1..40})" 'is missing'
check 'before is not an ancestor' false "$squash" "$p2" 'is not an ancestor of'

setup_match 1 "$p1" "$squash" "$base"
write_runs "$(run_json 501 "$p1" "" "" "" "" "" other-branch)"
check 'run from another head branch with the same head' false "$squash" "$base" 'no successful same-repository PR CI run'

setup_match 1 "$p1" "$squash" "$base"
write_branch_pulls "[$(pr_json 1 "$p1" "$squash"),$(pr_json 7 "$p1" "" release)]"
check 'head branch also used by another PR' false "$squash" "$base" 'branch has 2 pull request(s), not only #1'

setup_match 1 "$p1" "$squash" "$base"
write_timeline '[{"event":"base_ref_changed"},{"event":"merged"}]'
check 'PR changed its base branch' false "$squash" "$base" 'changed its base branch'

for event in automatic_base_change_succeeded automatic_base_change_failed; do
  setup_match 1 "$p1" "$squash" "$base"
  write_timeline "[{\"event\":\"$event\"},{\"event\":\"merged\"}]"
  check "PR base changed automatically ($event)" false "$squash" "$base" 'changed its base branch'
done

setup_match 1 "$p1" "$squash" "$base"
write_timeline '[{"event":"committed"},{"sha":"no event name"}]'
check 'timeline entry without an event name' false "$squash" "$base" 'changed its base branch'

setup_match 1 "$p1" "$squash" "$base"
rm -f "$scratch/api/timeline.json"
check 'PR timeline unavailable' false "$squash" "$base" 'cannot read the timeline of PR #1'

setup_match 5 "$p5" "$ws_squash" "$base"
check 'whitespace error in the pushed range' false "$ws_squash" "$base" 'whitespace check fails'

setup_match 3 "$p3" "$conflict_merge" "$conflict_before"
check 'conflicting merge-tree' false "$conflict_merge" "$conflict_before" 'conflicts or fails'

# Rename detection moved the PR's edit to docs/renamed.md. The tree matches the
# merge, but the PR selection never classified that path.
setup_match 4 "$p4" "$rename_merge" "$rename_before"
check 'merge moves a PR edit onto a renamed path' false "$rename_merge" "$rename_before" 'outside the PR diff'

# A description run needs its own successful check but can rely on the newest
# earlier code run, never on an older green run after a current failure.
setup_match 1 "$p1" "$mergecommit" "$base"
edit_run() {
  node -e 'const [id, label, pr, head, base] = process.argv.slice(1);
    console.log(JSON.stringify({ id: Number(id), run_number: Number(id), display_title: label, status: "completed",
      event: "pull_request", path: ".github/workflows/ci.yml", head_sha: head,
      head_repository: { full_name: "jatmn/jModGuard" },
      pull_requests: [{number: Number(pr), head: {sha: head}, base: {sha: base}}] }));' \
    "$1" "$2" "$3" "$p1" "$base"
}
write_runs "$(edit_run 500 'Validate PR #1: code' 1),$(edit_run 501 'Validate PR #1: code' 1),$(edit_run 502 'Check description edit for PR #1' 1),$(edit_run 503 'Validate PR #1: code' 2)"
edit_env=(JMODGUARD_REUSE_PR_EDIT=1 GITHUB_EVENT_NAME=pull_request GITHUB_REF=refs/pull/1/merge
  GITHUB_RUN_NUMBER=505 JMODGUARD_PR_BASE="$base" JMODGUARD_PR_HEAD="$p1")
printf '%s\n' '{"total_count":0}' >"$scratch/api/artifacts-502.json"
printf '%s\n' '{"status":"completed","conclusion":"success"}' >"$scratch/api/run-501.json"
check 'description edit reuses the latest matching code run' true:501 "$mergecommit" "$base" \
  'after a description edit' "${edit_env[@]}"
printf '%s\n' '{"status":"completed","conclusion":"failure"}' >"$scratch/api/run-501.json"
check 'description edit cannot reuse an earlier green result after a failure' false "$mergecommit" "$base" \
  'CI run 501 did not pass' "${edit_env[@]}"
printf '%s\n' '{"status":"completed","conclusion":"success"}' >"$scratch/api/run-501.json"
write_evidence 501 "$(tree_of "$moved_squash")" "$base" "$p1"
check 'description edit cannot reuse a different tested tree' false "$mergecommit" "$base" \
  'CI run 501 tested different inputs' "${edit_env[@]}"
printf '%s\n' '{"total_count":1}' >"$scratch/api/artifacts-502.json"
printf '%s\n' '{"status":"completed","conclusion":"success"}' >"$scratch/api/run-502.json"
write_jobs 502 success
write_evidence 502 "$(tree_of "$mergecommit")" "$base" "$p1"
check 'description edit reuses a newer full fallback' true:502 "$mergecommit" "$base" \
  'after a description edit' "${edit_env[@]}"
printf '%s\n' '{"status":"completed","conclusion":"failure"}' >"$scratch/api/run-502.json"
check 'description edit cannot bypass a failed full fallback' false "$mergecommit" "$base" \
  'CI run 502 did not pass' "${edit_env[@]}"

# A failed output write must not be read as permission to skip validation.
setup_match 1 "$p1" "$squash" "$base"
if env PATH="$scratch/bin:$PATH" API_DIR="$scratch/api" GITHUB_OUTPUT="$scratch/missing/dir/out" \
    GITHUB_REPOSITORY="$repo_name" GITHUB_EVENT_NAME=push GITHUB_REF=refs/heads/main GITHUB_SHA="$squash" \
    JMODGUARD_PUSH_BEFORE="$base" JMODGUARD_PUSH_FORCED=false bash "$script" >/dev/null 2>&1; then
  fail 'unwritable output must fail the job'
else
  echo 'ok - unwritable output fails the job'
fi

if [[ "$failures" != 0 ]]; then
  echo "reuse-pr-validation-test: $failures failure(s)" >&2
  exit 1
fi
echo 'reuse-pr-validation-test: ok'
