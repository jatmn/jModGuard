#!/usr/bin/env bash
# Exercise the actual plan transport with real Git and a simulated artifact API.
set -euo pipefail
root="$(git rev-parse --show-toplevel)"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT
mkdir -p "$scratch/repo/scripts" "$scratch/bin" "$scratch/runner" "$scratch/artifact"
cp "$root/scripts/publish-image.sh" "$root/scripts/prepare-publication.sh" "$scratch/repo/scripts/"
git init -q -b main "$scratch/repo"
cd "$scratch/repo"
git config user.name 'Publication fixture'
git config user.email 'publication@example.invalid'
git config commit.gpgsign false
git config tag.gpgsign false
git add .
git commit -qm base
base="$(git rev-parse HEAD)"
git tag v1.2.3
git remote add origin .
git commit -q --allow-empty -m later
later="$(git rev-parse HEAD)"
git checkout -q --detach "$base"
cat >"$scratch/bin/gh" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
if [[ "$1" == api ]]; then
  if [[ -f "$ARTIFACT_PLAN" ]]; then
    printf '123\t%s\n' "${ARTIFACT_EXPIRED:-false}"
  fi
elif [[ "$1 $2" == 'run download' ]]; then
  cp "$ARTIFACT_PLAN" "$RUNNER_TEMP/publication/plan.json"
else
  exit 2
fi
SH
chmod +x "$scratch/bin/gh"
export PATH="$scratch/bin:$PATH" RUNNER_TEMP="$scratch/runner" ARTIFACT_PLAN="$scratch/artifact/plan.json"
export GITHUB_ACTIONS=true GITHUB_REPOSITORY=jatmn/jModGuard GITHUB_EVENT_NAME=workflow_dispatch
export GITHUB_REF=refs/heads/main GITHUB_SHA="$base" GITHUB_RUN_ID=123
export GITHUB_RUN_ATTEMPT=1
export GITHUB_ACTOR=jatmn GITHUB_ACTOR_ID=12479882 GITHUB_TRIGGERING_ACTOR=jatmn
export GITHUB_OUTPUT="$scratch/outputs" JMODGUARD_PUBLISH_SOURCE=refs/tags/v1.2.3
bash scripts/prepare-publication.sh
cp "$RUNNER_TEMP/publication/plan.json" "$ARTIFACT_PLAN"
PLAN="$ARTIFACT_PLAN" BASE="$base" node -e 'const a=require("node:assert/strict"),fs=require("node:fs");const p=JSON.parse(fs.readFileSync(process.env.PLAN));a.equal(p.sha,process.env.BASE);a.equal(p.ref,"refs/tags/v1.2.3");'
git tag -f v1.2.3 "$later" >/dev/null
export GITHUB_RUN_ATTEMPT=2
rm -rf "$RUNNER_TEMP/publication"
: >"$GITHUB_OUTPUT"
bash scripts/prepare-publication.sh
cmp "$ARTIFACT_PLAN" "$RUNNER_TEMP/publication/plan.json"
grep -Fxq 'reused=true' "$GITHUB_OUTPUT"

# An expired plan cannot be treated as permission to resolve again.
if ARTIFACT_EXPIRED=true bash scripts/prepare-publication.sh >/dev/null 2>&1; then
  echo 'prepare-publication-test: accepted an expired plan' >&2; exit 1
fi

# Deleted/fully expired artifacts disappear from the API, too. A retry must not
# resolve the moved tag again even when GitHub returns a successful empty list.
mv "$ARTIFACT_PLAN" "$ARTIFACT_PLAN.saved"
rm -rf "$RUNNER_TEMP/publication"
if bash scripts/prepare-publication.sh >/dev/null 2>&1; then
  echo 'prepare-publication-test: rerun accepted missing plan' >&2; exit 1
fi
mv "$ARTIFACT_PLAN.saved" "$ARTIFACT_PLAN"

# A retry must restore the retained release even when the tag moved and the
# retried Release Please job reports another release.
export GITHUB_EVENT_NAME=push JMODGUARD_PUBLISH_SOURCE='' JMODGUARD_RELEASE_TAG=v1.2.3 JMODGUARD_RELEASE_SHA="$later"
export GITHUB_RUN_ATTEMPT=1
rm -rf "$ARTIFACT_PLAN" "$RUNNER_TEMP/publication"
bash scripts/prepare-publication.sh
cp "$RUNNER_TEMP/publication/plan.json" "$ARTIFACT_PLAN"
PLAN="$ARTIFACT_PLAN" node - <<'JS'
const a = require('node:assert/strict'), fs = require('node:fs');
const p = JSON.parse(fs.readFileSync(process.env.PLAN));
a.equal(p.sha, process.env.JMODGUARD_RELEASE_SHA, 'plan must select the release source');
a.equal(p.commit, process.env.GITHUB_SHA, 'plan must retain the workflow identity');
a.equal(p.mode, 'release');
a.equal(p.tag, 'v1.2.3');
JS
git tag -f v1.2.3 "$base" >/dev/null
export GITHUB_RUN_ATTEMPT=2 JMODGUARD_RELEASE_TAG=v9.9.9 JMODGUARD_RELEASE_SHA="$base"
rm -rf "$RUNNER_TEMP/publication"
: >"$GITHUB_OUTPUT"
bash scripts/prepare-publication.sh
grep -Fxq 'release_tag=v1.2.3' "$GITHUB_OUTPUT"
grep -Fxq "release_sha=$later" "$GITHUB_OUTPUT"
cmp "$ARTIFACT_PLAN" "$RUNNER_TEMP/publication/plan.json"
export JMODGUARD_RELEASE_TAG=v1.2.3

# A tag that differs from the release or the pushed commit must fail without a plan.
rm -rf "$ARTIFACT_PLAN" "$RUNNER_TEMP/publication"
export GITHUB_RUN_ATTEMPT=1
git tag -f v1.2.3 "$later" >/dev/null
if bash scripts/prepare-publication.sh >"$scratch/rejected" 2>&1; then
  echo 'prepare-publication-test: accepted mismatched release SHA' >&2; exit 1
fi
test ! -f "$RUNNER_TEMP/publication/plan.json"
unset JMODGUARD_RELEASE_TAG JMODGUARD_RELEASE_SHA
if GITHUB_REF=refs/tags/v1.2.3 bash scripts/prepare-publication.sh >"$scratch/rejected" 2>&1; then
  echo 'prepare-publication-test: accepted tag-push drift' >&2; exit 1
fi
test ! -f "$RUNNER_TEMP/publication/plan.json"

echo 'prepare-publication-test: ok'
